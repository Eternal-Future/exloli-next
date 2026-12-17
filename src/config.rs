use std::time::Duration;

use anyhow::Result;
use duration_str::deserialize_duration;
use once_cell::sync::OnceCell;
use serde::Deserialize;
use teloxide::types::{ChatId, Recipient};
pub static CHANNEL_ID: OnceCell<String> = OnceCell::new();

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// 日志等级
    pub log_level: String,
    /// 同时下载线程数量
    pub threads_num: usize,
    /// 定时爬取间隔
    #[serde(deserialize_with = "deserialize_duration")]
    pub interval: Duration,
    /// Sqlite 数据库位置
    pub database_url: String,
    pub exhentai: ExHentai,
    pub telegraph: Telegraph,
    pub telegram: Telegram,
    pub s3: S3,
    #[serde(default)]
    pub translator: Translator,
}

/// 站点类型
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Site {
    /// 表站 e-hentai.org
    Ehentai,
    /// 里站 exhentai.org
    Exhentai,
}

impl Site {
    pub fn base_url(&self) -> &'static str {
        match self {
            Site::Ehentai => "https://e-hentai.org",
            Site::Exhentai => "https://exhentai.org",
        }
    }

    pub fn host(&self) -> &'static str {
        match self {
            Site::Ehentai => "e-hentai.org",
            Site::Exhentai => "exhentai.org",
        }
    }
}

/// 代理类型
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProxyMode {
    /// 不使用代理
    None,
    /// 半代理：仅刷新 igneous 时使用
    Half,
    /// 全代理：所有流量都使用代理
    Full,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Proxy {
    /// 代理模式
    pub mode: ProxyMode,
    /// 代理地址，格式：http://host:port 或 socks5://host:port
    pub url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExHentai {
    /// 站点选择
    #[serde(default = "default_site")]
    pub site: Site,
    /// 基础 cookie (ipb_member_id 和 ipb_pass_hash)
    pub cookie: String,
    /// igneous 值（可选，如果站点是 exhentai 且需要自动刷新）
    pub igneous: Option<String>,
    /// 是否自动刷新 igneous（仅 exhentai 有效）
    #[serde(default)]
    pub auto_refresh_igneous: bool,
    /// 刷新 igneous 的 cron 表达式（默认每天 0 点）
    #[serde(default = "default_refresh_cron")]
    pub refresh_cron: String,
    /// 代理配置
    #[serde(default = "default_proxy")]
    pub proxy: Proxy,
    /// 搜索参数
    pub search_params: Vec<(String, String)>,
    /// 最大遍历画廊数量
    pub search_count: usize,
    /// 翻译文件的位置
    pub trans_file: String,
}

fn default_site() -> Site {
    Site::Exhentai
}

fn default_refresh_cron() -> String {
    "0 0 0 * * * *".to_string()
}

fn default_proxy() -> Proxy {
    Proxy { mode: ProxyMode::None, url: None }
}

impl ExHentai {
    /// 获取完整的 cookie 字符串
    pub fn full_cookie(&self) -> String {
        if let Some(ref igneous) = self.igneous {
            format!("{}; igneous={}", self.cookie, igneous)
        } else {
            self.cookie.clone()
        }
    }

    /// 获取基础 cookie (不含 igneous)
    pub fn base_cookie(&self) -> &str {
        &self.cookie
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Telegraph {
    /// Telegraph token
    pub access_token: String,
    /// 文章作者名称
    pub author_name: String,
    /// 文章作者连接
    pub author_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Telegram {
    /// 频道 id
    pub channel_id: Recipient,
    /// bot 名称
    pub bot_id: String,
    /// bot token
    pub token: String,
    /// 讨论组 ID
    pub group_id: ChatId,
    /// 入口讨论组 ID
    pub auth_group_id: ChatId,
}

#[derive(Debug, Clone, Deserialize)]
pub struct S3 {
    /// region
    pub region: String,
    /// S3 endpoint
    pub endpoint: String,
    /// bucket 名称
    pub bucket: String,
    /// access-key
    pub access_key: String,
    /// secret-key
    pub secret_key: String,
    /// 公开访问连接
    pub host: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Translator {
    /// 是否启用 Modal Saber-Translator 翻译功能
    #[serde(default)]
    pub enabled: bool,
    /// Modal 部署生成的端点根 URL
    #[serde(default)]
    pub endpoint: String,
    /// Modal 端点鉴权 Token（对应 SABER_API_TOKEN）
    #[serde(default)]
    pub api_token: String,
    /// HQ 多图上下文每批发送页数
    #[serde(default = "default_translator_batch_size")]
    pub batch_size: usize,
    /// 目标语言
    #[serde(default = "default_translator_target_language")]
    pub target_language: String,
    /// 输出图片格式（jpeg / png）
    #[serde(default = "default_translator_output_format")]
    pub output_format: String,
    /// Modal 冷启动最大等待秒数
    #[serde(default = "default_translator_cold_start_timeout_secs")]
    pub cold_start_timeout_secs: u64,
    /// 单批翻译请求超时秒数
    #[serde(default = "default_translator_request_timeout_secs")]
    pub request_timeout_secs: u64,
    /// 译文图片上传到 S3 时的目录前缀
    #[serde(default = "default_translator_s3_prefix")]
    pub s3_prefix: String,
}

impl Default for Translator {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: String::new(),
            api_token: String::new(),
            batch_size: default_translator_batch_size(),
            target_language: default_translator_target_language(),
            output_format: default_translator_output_format(),
            cold_start_timeout_secs: default_translator_cold_start_timeout_secs(),
            request_timeout_secs: default_translator_request_timeout_secs(),
            s3_prefix: default_translator_s3_prefix(),
        }
    }
}

fn default_translator_batch_size() -> usize {
    3
}

fn default_translator_target_language() -> String {
    "zh".to_string()
}

fn default_translator_output_format() -> String {
    "jpeg".to_string()
}

fn default_translator_cold_start_timeout_secs() -> u64 {
    300
}

fn default_translator_request_timeout_secs() -> u64 {
    300
}

fn default_translator_s3_prefix() -> String {
    "st".to_string()
}

impl Config {
    pub fn new(path: &str) -> Result<Self> {
        let s = std::fs::read_to_string(path)?;
        Ok(toml::from_str(&s)?)
    }

    /// 更新配置文件中的 igneous 值
    pub fn update_igneous_in_file(config_path: &str, new_igneous: &str) -> Result<()> {
        let content = std::fs::read_to_string(config_path)?;

        // 使用正则表达式替换 igneous 行
        let re = regex::Regex::new(r#"(?m)^igneous\s*=\s*"[^"]*""#)?;
        let new_content = re.replace(&content, format!(r#"igneous = "{}""#, new_igneous));

        std::fs::write(config_path, new_content.as_bytes())?;
        Ok(())
    }
}
