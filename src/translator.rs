use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::config::Translator;

#[derive(Debug, Clone)]
pub struct SaberTranslatorClient {
    config: Translator,
    client: Client,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub ready: bool,
    #[serde(default)]
    pub gpu: String,
    #[serde(default)]
    pub batch_size: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct WakeUpResult {
    pub gpu: String,
    pub elapsed_secs: u64,
    pub server_batch_size: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct BatchPageInput {
    pub index: usize,
    pub filename: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct TranslatedPageOutput {
    pub index: usize,
    pub bubble_count: usize,
    pub translated: bool,
    pub extension: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextPair {
    pub source: String,
    pub target: String,
}

#[derive(Debug, Clone)]
pub struct BatchTranslateResult {
    pub pages: Vec<TranslatedPageOutput>,
    pub context_tail: Vec<ContextPair>,
}

#[derive(Debug, Serialize)]
struct WirePageInput {
    index: usize,
    image_base64: String,
    filename: String,
}

#[derive(Debug, Serialize)]
struct WireBatchRequest<'a> {
    pages: Vec<WirePageInput>,
    target_language: &'a str,
    output_format: &'a str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    previous_context: Vec<ContextPair>,
}

#[derive(Debug, Deserialize)]
struct WirePageOutput {
    index: usize,
    #[serde(default)]
    bubble_count: usize,
    #[serde(default)]
    translated: bool,
    #[serde(default = "default_ext")]
    extension: String,
    image_base64: String,
}

fn default_ext() -> String {
    "jpg".to_string()
}

#[derive(Debug, Deserialize)]
struct WireBatchResponse {
    pages: Vec<WirePageOutput>,
    #[serde(default)]
    context_tail: Vec<ContextPair>,
    #[serde(default)]
    elapsed_ms: u64,
}

impl SaberTranslatorClient {
    pub fn new(config: Translator) -> Result<Self> {
        let client = Client::builder().connect_timeout(Duration::from_secs(30)).build()?;
        Ok(Self { config, client })
    }

    pub fn is_enabled(&self) -> bool {
        self.config.enabled && !self.config.endpoint.trim().is_empty()
    }

    pub fn batch_size(&self) -> usize {
        self.config.batch_size.max(1)
    }

    pub fn s3_prefix(&self) -> &str {
        self.config.s3_prefix.trim_matches('/')
    }

    fn endpoint_url(&self, path: &str) -> String {
        let base = self.config.endpoint.trim().trim_end_matches('/');
        format!("{base}{path}")
    }

    fn apply_auth(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let token = self.config.api_token.trim();
        if token.is_empty() {
            builder
        } else {
            builder.bearer_auth(token)
        }
    }

    /// 唤醒并等待 Modal GPU 容器完成冷启动和模型加载
    pub async fn wake_up(&self) -> Result<WakeUpResult> {
        if !self.is_enabled() {
            bail!("翻译服务未启用，请在 config.toml 的 [translator] 中启用并配置 endpoint");
        }

        let url = self.endpoint_url("/health");
        let max_wait = Duration::from_secs(self.config.cold_start_timeout_secs.max(30));
        let started = Instant::now();
        let mut attempt: u32 = 0;

        loop {
            attempt += 1;
            let elapsed = started.elapsed();
            if elapsed >= max_wait {
                bail!("Modal 翻译服务冷启动超时（已等待 {} 秒）", max_wait.as_secs());
            }
            let remaining = max_wait.saturating_sub(elapsed);
            let req_timeout = remaining.min(Duration::from_secs(120));

            info!("唤醒 Modal 翻译服务（第 {} 次尝试）: {}", attempt, url);
            let req = self.apply_auth(self.client.get(&url).timeout(req_timeout));

            match req.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        let health: HealthResponse =
                            resp.json().await.context("解析 Modal /health 响应失败")?;
                        if health.ready {
                            let gpu =
                                if health.gpu.is_empty() { "GPU".to_string() } else { health.gpu };
                            return Ok(WakeUpResult {
                                gpu,
                                elapsed_secs: started.elapsed().as_secs(),
                                server_batch_size: health.batch_size,
                            });
                        }
                        warn!("Modal 容器尚未就绪（ready=false），继续等待...");
                    } else if matches!(
                        status,
                        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
                    ) {
                        let body = resp.text().await.unwrap_or_default();
                        bail!("Modal 端点校验失败 ({}): {}", status, body);
                    } else {
                        let body = resp.text().await.unwrap_or_default();
                        warn!("Modal 冷启动返回状态 {}，将继续重试: {}", status, body);
                    }
                }
                Err(err) => {
                    warn!("Modal 冷启动请求暂未就绪（第 {} 次）: {}", attempt, err);
                }
            }

            let wait = Duration::from_secs(5).min(max_wait.saturating_sub(started.elapsed()));
            if wait.is_zero() {
                bail!("Modal 翻译服务冷启动超时（已等待 {} 秒）", max_wait.as_secs());
            }
            tokio::time::sleep(wait).await;
        }
    }

    /// 发送一批图片到 Modal 端点进行本地 OCR + 多页上下文 LLM 翻译
    pub async fn translate_batch(
        &self,
        pages: &[BatchPageInput],
        previous_context: &[ContextPair],
    ) -> Result<BatchTranslateResult> {
        if pages.is_empty() {
            return Ok(BatchTranslateResult { pages: Vec::new(), context_tail: Vec::new() });
        }
        if !self.is_enabled() {
            bail!("翻译服务未启用");
        }

        let url = self.endpoint_url("/v1/translate/batch");
        let wire_pages = pages
            .iter()
            .map(|p| WirePageInput {
                index: p.index,
                image_base64: STANDARD.encode(&p.bytes),
                filename: p.filename.clone(),
            })
            .collect::<Vec<_>>();
        let payload = WireBatchRequest {
            pages: wire_pages,
            target_language: &self.config.target_language,
            output_format: &self.config.output_format,
            previous_context: previous_context.to_vec(),
        };
        let timeout = Duration::from_secs(self.config.request_timeout_secs.max(60));

        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 1..=3 {
            let req = self.apply_auth(self.client.post(&url).timeout(timeout).json(&payload));
            match req.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        let parsed: WireBatchResponse =
                            resp.json().await.context("解析 Modal 翻译响应失败")?;
                        info!(
                            "Modal 批次翻译完成: {} 页, 上下文尾句 {}, 耗时 {} ms",
                            parsed.pages.len(),
                            parsed.context_tail.len(),
                            parsed.elapsed_ms
                        );
                        let mut out = Vec::with_capacity(parsed.pages.len());
                        for item in parsed.pages {
                            let bytes = STANDARD
                                .decode(item.image_base64.trim())
                                .context("解码 Modal 返回的图片 base64 失败")?;
                            out.push(TranslatedPageOutput {
                                index: item.index,
                                bubble_count: item.bubble_count,
                                translated: item.translated,
                                extension: item.extension,
                                bytes,
                            });
                        }
                        return Ok(BatchTranslateResult {
                            pages: out,
                            context_tail: parsed.context_tail,
                        });
                    }

                    let body = resp.text().await.unwrap_or_default();
                    let retryable = matches!(
                        status,
                        StatusCode::TOO_MANY_REQUESTS
                            | StatusCode::BAD_GATEWAY
                            | StatusCode::SERVICE_UNAVAILABLE
                            | StatusCode::GATEWAY_TIMEOUT
                    );
                    if !retryable || attempt == 3 {
                        bail!("Modal 翻译请求失败 ({}): {}", status, body);
                    }
                    warn!(
                        "Modal 批次翻译返回可重试状态 {}（第 {}/3 次）: {}",
                        status, attempt, body
                    );
                    last_err = Some(anyhow!("HTTP {}: {}", status, body));
                }
                Err(err) => {
                    if attempt == 3 {
                        return Err(err).context("调用 Modal 翻译端点失败");
                    }
                    warn!("Modal 批次翻译网络异常（第 {}/3 次）: {}", attempt, err);
                    last_err = Some(err.into());
                }
            }
            tokio::time::sleep(Duration::from_secs(5 * attempt as u64)).await;
        }

        Err(last_err.unwrap_or_else(|| anyhow!("Modal 批次翻译失败")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_endpoint_urls() {
        let cfg = Translator {
            enabled: true,
            endpoint: "https://example.modal.run/".to_string(),
            s3_prefix: "/st/".to_string(),
            ..Default::default()
        };
        let client = SaberTranslatorClient::new(cfg).unwrap();
        assert!(client.is_enabled());
        assert_eq!(client.endpoint_url("/health"), "https://example.modal.run/health");
        assert_eq!(client.s3_prefix(), "st");
    }

    #[test]
    fn parses_health_response() {
        let raw = r#"{"status":"ok","mode":"hq","ready":true,"gpu":"NVIDIA L4","batch_size":3}"#;
        let parsed: HealthResponse = serde_json::from_str(raw).unwrap();
        assert!(parsed.ready);
        assert_eq!(parsed.gpu, "NVIDIA L4");
        assert_eq!(parsed.batch_size, Some(3));
    }
}
