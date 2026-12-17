use std::backtrace::Backtrace;
use std::collections::HashMap;
use std::future::Future;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use chrono::{Datelike, Utc};
use futures::StreamExt;
use regex::Regex;
use reqwest::{Client, StatusCode};
use telegraph_rs::{html_to_node, Telegraph};
use teloxide::prelude::*;
use teloxide::types::MessageId;
use teloxide::utils::html::{code_inline, escape, link};
use tokio::task::JoinHandle;
use tokio::time;
use tracing::{debug, error, info, Instrument};

use crate::bot::Bot;
use crate::config::Config;
use crate::database::{
    GalleryEntity, ImageEntity, MessageEntity, PageEntity, PollEntity, TelegraphEntity,
};
use crate::ehentai::{EhClient, EhGallery, EhGalleryUrl, GalleryInfo};
use crate::s3::S3Uploader;
use crate::tags::EhTagTransDB;
use crate::translator::{BatchPageInput, ContextPair, SaberTranslatorClient};
use crate::utils::pad_left;

#[derive(Debug, Clone)]
pub struct ExloliUploader {
    ehentai: EhClient,
    telegraph: Telegraph,
    bot: Bot,
    config: Config,
    trans: EhTagTransDB,
}

impl ExloliUploader {
    pub async fn new(
        config: Config,
        ehentai: EhClient,
        bot: Bot,
        trans: EhTagTransDB,
    ) -> Result<Self> {
        let telegraph = Telegraph::new(&config.telegraph.author_name)
            .author_url(&config.telegraph.author_url)
            .access_token(&config.telegraph.access_token)
            .create()
            .await?;
        Ok(Self { ehentai, config, telegraph, bot, trans })
    }

    /// 每隔 interval 分钟检查一次
    pub async fn start(&self) {
        loop {
            info!("开始扫描 E 站 本子");
            self.check().await;
            info!("扫描完毕，等待 {:?} 后继续", self.config.interval);
            time::sleep(self.config.interval).await;
        }
    }

    /// 根据配置文件，扫描前 N 个本子，并进行上传或者更新
    #[tracing::instrument(skip(self))]
    async fn check(&self) {
        let stream = self
            .ehentai
            .search_iter(&self.config.exhentai.search_params)
            .take(self.config.exhentai.search_count);
        tokio::pin!(stream);
        while let Some(next) = stream.next().await {
            // 错误不要上抛，避免影响后续画廊
            if let Err(err) = self.try_update(&next, true).await {
                error!("check_and_update: {:?}\n{}", err, Backtrace::force_capture());
            }
            if let Err(err) = self.try_upload(&next, true).await {
                error!("check_and_upload: {:?}\n{}", err, Backtrace::force_capture());
            }
            time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// 检查指定画廊是否已经上传，如果没有则进行上传
    ///
    /// 为了避免绕晕自己，这次不考虑父子画廊，只要 id 不同就视为新画廊，只要是新画廊就进行上传
    #[tracing::instrument(skip(self))]
    pub async fn try_upload(&self, gallery: &EhGalleryUrl, check: bool) -> Result<()> {
        if check
            && GalleryEntity::check(gallery.id()).await?
            && MessageEntity::get_by_gallery(gallery.id()).await?.is_some()
        {
            return Ok(());
        }

        let gallery = self.ehentai.get_gallery(gallery).await?;
        // 上传图片、发布文章
        self.upload_gallery_image(&gallery).await?;
        let article = self.publish_telegraph_article(&gallery).await?;
        self.publish_to_channel(&gallery, &article.url, None, true).await?;

        Ok(())
    }

    /// 获取画廊、上传图片到对象存储并发布 Telegraph（不自动发到频道），支持实时进度回调
    #[tracing::instrument(skip(self, on_progress))]
    pub async fn fetch_and_publish_telegraph<F, Fut>(
        &self,
        gallery_url: &EhGalleryUrl,
        mut on_progress: F,
    ) -> Result<(EhGallery, String)>
    where
        F: FnMut(String, bool) -> Fut,
        Fut: Future<Output = ()>,
    {
        on_progress("🔍 [1/3] 正在获取画廊信息...".to_string(), true).await;
        let gallery = self.ehentai.get_gallery(gallery_url).await?;
        let total = gallery.pages.len();
        on_progress(format!("📥 [2/3] 正在同步画廊图片到对象存储（共 {} 页）...", total), true)
            .await;

        {
            let (ptx, mut prx) = tokio::sync::mpsc::unbounded_channel();
            let upload_fut = self.upload_gallery_image_with_progress(&gallery, Some(ptx));
            tokio::pin!(upload_fut);
            let mut prx_open = true;
            loop {
                tokio::select! {
                    res = &mut upload_fut => {
                        res?;
                        break;
                    }
                    maybe_progress = prx.recv(), if prx_open => {
                        match maybe_progress {
                            Some((done, total)) => {
                                let pct = if total == 0 { 100 } else { done * 100 / total };
                                on_progress(
                                    format!(
                                        "📥 [2/3] 正在下载并上传图片到对象存储：{}/{} 页（{}%）...",
                                        done, total, pct
                                    ),
                                    done == total,
                                )
                                .await;
                            }
                            None => prx_open = false,
                        }
                    }
                }
            }
        }

        on_progress("📝 [3/3] 图片处理完成，正在生成 Telegraph 页面...".to_string(), true).await;
        let article = self.publish_telegraph_article(&gallery).await?;
        Ok((gallery, article.url))
    }

    /// 临时翻译画廊：全程不写入数据库（仅只读复用已有 S3 原图缓存），支持冷启动与逐批实时进度
    #[tracing::instrument(skip(self, translator, on_progress))]
    pub async fn translate_and_publish_telegraph<F, Fut>(
        &self,
        gallery_url: &EhGalleryUrl,
        translator: &SaberTranslatorClient,
        mut on_progress: F,
    ) -> Result<(EhGallery, String, usize)>
    where
        F: FnMut(String, bool) -> Fut,
        Fut: Future<Output = ()>,
    {
        on_progress(
            "⏳ [1/4] 正在唤醒 Modal 翻译服务（冷启动可能需要 1~3 分钟）...".to_string(),
            true,
        )
        .await;

        let wake = {
            let wake_started = Instant::now();
            let wake_fut = translator.wake_up();
            tokio::pin!(wake_fut);
            let mut wake_ticker = time::interval_at(
                time::Instant::now() + Duration::from_secs(10),
                Duration::from_secs(10),
            );
            loop {
                tokio::select! {
                    res = &mut wake_fut => break res?,
                    _ = wake_ticker.tick() => {
                        on_progress(
                            format!(
                                "⏳ [1/4] 正在冷启动 Modal GPU 并加载模型（已等待 {} 秒）...",
                                wake_started.elapsed().as_secs()
                            ),
                            true,
                        )
                        .await;
                    }
                }
            }
        };

        on_progress(
            format!(
                "✅ [1/4] Modal 服务已就绪（{}，耗时 {} 秒）\n🔍 [2/4] 正在获取画廊信息...",
                wake.gpu, wake.elapsed_secs
            ),
            true,
        )
        .await;

        let gallery = self.ehentai.get_gallery(gallery_url).await?;
        if gallery.pages.is_empty() {
            bail!("画廊中没有可翻译的图片");
        }

        // 只读检查数据库中的已有图片缓存（绝不写入 image / page 表）
        let mut page_plans = Vec::with_capacity(gallery.pages.len());
        let mut cached_count = 0usize;
        for page in &gallery.pages {
            let cached_url = ImageEntity::get_by_hash(page.hash()).await?.map(|img| img.url());
            if cached_url.is_some() {
                cached_count += 1;
            }
            page_plans.push((page.clone(), cached_url));
        }

        let total = page_plans.len();
        let batch_size = translator.batch_size();
        let prefix = translator.s3_prefix();
        let s3 = S3Uploader::new(&self.config.s3)?;
        let http = Client::builder()
            .timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(30))
            .build()?;

        on_progress(
            format!(
                "📦 [2/4] 画廊共 {} 页（命中原图缓存 {} 页），开始分批翻译（每批 {} 页）...",
                total, cached_count, batch_size
            ),
            true,
        )
        .await;

        let mut translated_urls = Vec::with_capacity(total);
        let mut translated_count = 0usize;
        let mut previous_context: Vec<ContextPair> = Vec::new();

        for (chunk_idx, chunk) in page_plans.chunks(batch_size).enumerate() {
            let start = chunk_idx * batch_size;
            let end = (start + chunk.len()).min(total);
            let done_before = start;
            let base_pct = done_before * 100 / total;

            on_progress(
                format!(
                    "📥 [3/4] 正在获取第 {}-{} / {} 页原图（总进度 {}%）...",
                    start + 1,
                    end,
                    total,
                    base_pct
                ),
                true,
            )
            .await;

            let mut batch_inputs = Vec::with_capacity(chunk.len());
            let mut active_meta = Vec::with_capacity(chunk.len());

            for (offset, (page, cached_url)) in chunk.iter().enumerate() {
                let page_index = start + offset;
                let (bytes, filename, orig_ext) = if let Some(url) = cached_url {
                    let bytes =
                        http.get(url).send().await?.error_for_status()?.bytes().await?.to_vec();
                    let ext = url
                        .split('?')
                        .next()
                        .unwrap_or(url)
                        .rsplit('.')
                        .next()
                        .unwrap_or("jpg")
                        .to_string();
                    (bytes, format!("{}.{}", page.hash(), ext), ext)
                } else {
                    let (_, img_url) = self.ehentai.get_image_url(page).await?;
                    let ext = img_url
                        .split('?')
                        .next()
                        .unwrap_or(&img_url)
                        .rsplit('.')
                        .next()
                        .unwrap_or("jpg")
                        .to_string();
                    if ext.eq_ignore_ascii_case("gif") {
                        debug!("跳过 GIF 页面: {}", page.page());
                        continue;
                    }
                    let bytes = http
                        .get(&img_url)
                        .send()
                        .await?
                        .error_for_status()?
                        .bytes()
                        .await?
                        .to_vec();
                    (bytes, format!("{}.{}", page.hash(), ext), ext)
                };

                batch_inputs.push(BatchPageInput { index: page_index, filename, bytes });
                active_meta.push((
                    page_index,
                    page.hash().to_string(),
                    cached_url.clone(),
                    orig_ext,
                ));

                if offset + 1 < chunk.len() {
                    on_progress(
                        format!(
                            "📥 [3/4] 正在获取第 {}-{} / {} 页原图（本批 {}/{}，总进度 {}%）...",
                            start + 1,
                            end,
                            total,
                            offset + 1,
                            chunk.len(),
                            base_pct
                        ),
                        false,
                    )
                    .await;
                }
            }

            if batch_inputs.is_empty() {
                continue;
            }

            on_progress(
                format!(
                    "🔄 [3/4] 正在翻译第 {}-{} / {} 页（总进度 {}%）...",
                    start + 1,
                    end,
                    total,
                    base_pct
                ),
                true,
            )
            .await;

            let batch_result = {
                let batch_started = Instant::now();
                let batch_fut = translator.translate_batch(&batch_inputs, &previous_context);
                tokio::pin!(batch_fut);
                let mut batch_ticker = time::interval_at(
                    time::Instant::now() + Duration::from_secs(15),
                    Duration::from_secs(15),
                );
                loop {
                    tokio::select! {
                        res = &mut batch_fut => break res?,
                        _ = batch_ticker.tick() => {
                            on_progress(
                                format!(
                                    "🔄 [3/4] 正在翻译第 {}-{} / {} 页（本批已耗时 {} 秒，总进度 {}%）...",
                                    start + 1,
                                    end,
                                    total,
                                    batch_started.elapsed().as_secs(),
                                    base_pct
                                ),
                                true,
                            )
                            .await;
                        }
                    }
                }
            };

            if !batch_result.context_tail.is_empty() {
                previous_context = batch_result.context_tail;
            }
            let mut output_map = batch_result
                .pages
                .into_iter()
                .map(|item| (item.index, item))
                .collect::<HashMap<_, _>>();

            let after_pct = end * 100 / total;
            on_progress(
                format!(
                    "☁️ [3/4] 正在上传第 {}-{} / {} 页结果图到对象存储（总进度 {}%）...",
                    start + 1,
                    end,
                    total,
                    after_pct
                ),
                true,
            )
            .await;

            for (page_index, hash, cached_url, orig_ext) in active_meta {
                let result = output_map
                    .remove(&page_index)
                    .ok_or_else(|| anyhow!("Modal 返回结果缺少第 {} 页", page_index + 1))?;
                if result.translated {
                    let ext =
                        if result.extension.is_empty() { "jpg" } else { result.extension.as_str() };
                    let key = if prefix.is_empty() {
                        format!("translated/{}/{}.{}", gallery.url.id(), hash, ext)
                    } else {
                        format!("{}/{}/{}.{}", prefix, gallery.url.id(), hash, ext)
                    };
                    s3.upload(&key, &mut result.bytes.as_slice()).await?;
                    translated_urls.push(format!("https://{}/{}", self.config.s3.host, key));
                    translated_count += 1;
                } else if let Some(url) = cached_url {
                    translated_urls.push(url);
                } else {
                    // 未命中原图缓存且该页无气泡：直接上传原图结果到临时译图目录，不写数据库
                    let ext = if result.extension.is_empty() {
                        orig_ext.as_str()
                    } else {
                        result.extension.as_str()
                    };
                    let key = if prefix.is_empty() {
                        format!("translated/{}/{}.{}", gallery.url.id(), hash, ext)
                    } else {
                        format!("{}/{}/{}.{}", prefix, gallery.url.id(), hash, ext)
                    };
                    s3.upload(&key, &mut result.bytes.as_slice()).await?;
                    translated_urls.push(format!("https://{}/{}", self.config.s3.host, key));
                }
            }
        }

        if translated_urls.is_empty() {
            bail!("画廊中没有可发布的图片");
        }

        on_progress(
            format!(
                "📝 [4/4] 全部 {} 页处理完成（已译 {} 页），正在生成 Telegraph 页面...",
                translated_urls.len(),
                translated_count
            ),
            true,
        )
        .await;
        let title = format!("[ST自动翻译]{}", gallery.title_jp());
        let article = self.publish_telegraph_urls(&gallery, &translated_urls, &title).await?;
        Ok((gallery, article.url, translated_count))
    }

    /// 将指定画廊和 Telegraph 链接发布到 Telegram 频道
    #[tracing::instrument(skip(self, gallery))]
    pub async fn publish_to_channel(
        &self,
        gallery: &EhGallery,
        article_url: &str,
        title_prefix: Option<&str>,
        save_to_db: bool,
    ) -> Result<Message> {
        let text = self.create_message_text_with_prefix(gallery, article_url, title_prefix).await?;
        // 翻译版优先回复原画廊频道消息；原版则回复父画廊频道消息
        let reply_msg_id = if title_prefix.is_some() {
            match MessageEntity::get_by_gallery(gallery.url.id()).await? {
                Some(orig) => Some(orig.id),
                None => match &gallery.parent {
                    Some(parent) => {
                        MessageEntity::get_by_gallery(parent.id()).await?.map(|pmsg| pmsg.id)
                    }
                    None => None,
                },
            }
        } else if let Some(parent) = &gallery.parent {
            MessageEntity::get_by_gallery(parent.id()).await?.map(|pmsg| pmsg.id)
        } else {
            None
        };

        let msg = if let Some(reply_id) = reply_msg_id {
            self.bot
                .send_message(self.config.telegram.channel_id.clone(), text)
                .reply_to_message_id(MessageId(reply_id))
                .await?
        } else {
            self.bot.send_message(self.config.telegram.channel_id.clone(), text).await?
        };

        if save_to_db {
            MessageEntity::create(msg.id.0, gallery.url.id()).await?;
            TelegraphEntity::create(gallery.url.id(), article_url).await?;
            GalleryEntity::create(gallery).await?;
        }

        Ok(msg)
    }

    /// 检查指定画廊是否有更新，比如标题、标签
    #[tracing::instrument(skip(self))]
    pub async fn try_update(&self, gallery: &EhGalleryUrl, check: bool) -> Result<()> {
        let entity = match GalleryEntity::get(gallery.id()).await? {
            Some(v) => v,
            _ => return Ok(()),
        };
        let message = match MessageEntity::get_by_gallery(gallery.id()).await? {
            Some(v) => v,
            _ => return Ok(()),
        };

        // 2 天内创建的画廊，每天都尝试更新
        // 7 天内创建的画廊，每 3 天尝试更新
        // 14 天内创建的画廊，每 7 天尝试更新
        // 其余的，每 14 天尝试更新
        let now = Utc::now().date_naive();
        let seed = match now - message.publish_date {
            d if d < chrono::Duration::days(2) => 1,
            d if d < chrono::Duration::days(7) => 3,
            d if d < chrono::Duration::days(14) => 7,
            _ => 14,
        };
        if check && now.day() % seed != 0 {
            return Ok(());
        }

        // 检查 tag 和标题是否有变化
        let gallery = self.ehentai.get_gallery(gallery).await?;

        if gallery.tags != entity.tags.0 || gallery.title != entity.title {
            let telegraph = TelegraphEntity::get(gallery.url.id()).await?.unwrap();
            let text = self.create_message_text(&gallery, &telegraph.url).await?;
            self.bot
                .edit_message_text(
                    self.config.telegram.channel_id.clone(),
                    MessageId(message.id),
                    text,
                )
                .await?;
        }

        GalleryEntity::create(&gallery).await?;

        Ok(())
    }

    /// 重新发布指定画廊的文章，并更新消息
    pub async fn republish(&self, gallery: &GalleryEntity, msg: &MessageEntity) -> Result<()> {
        info!("重新发布：{}", msg.id);
        let article = self.publish_telegraph_article(gallery).await?;
        let text = self.create_message_text(gallery, &article.url).await?;
        self.bot
            .edit_message_text(self.config.telegram.channel_id.clone(), MessageId(msg.id), text)
            .await?;
        TelegraphEntity::update(gallery.id, &article.url).await?;
        Ok(())
    }

    /// 检查 telegraph 文章是否正常
    pub async fn check_telegraph(&self, url: &str) -> Result<bool> {
        Ok(Client::new().head(url).send().await?.status() != StatusCode::NOT_FOUND)
    }
}

impl ExloliUploader {
    /// 获取某个画廊里的所有图片，并且上传到对象存储，如果已经上传过的，会跳过上传
    async fn upload_gallery_image(&self, gallery: &EhGallery) -> Result<()> {
        self.upload_gallery_image_with_progress(gallery, None).await
    }

    async fn upload_gallery_image_with_progress(
        &self,
        gallery: &EhGallery,
        progress_tx: Option<tokio::sync::mpsc::UnboundedSender<(usize, usize)>>,
    ) -> Result<()> {
        // 扫描所有图片
        // 对于已经上传过的图片，不需要重复上传，只需要插入 PageEntity 记录即可
        let total_pages = gallery.pages.len();
        let mut cached_count = 0usize;
        let mut pages = vec![];
        for page in &gallery.pages {
            match ImageEntity::get_by_hash(page.hash()).await? {
                Some(img) => {
                    // NOTE: 此处存在重复插入的可能，但是由于 PageEntity::create 使用 OR IGNORE，所以不影响
                    PageEntity::create(page.gallery_id(), page.page(), img.id).await?;
                    cached_count += 1;
                }
                None => pages.push(page.clone()),
            }
        }
        info!("需要下载&上传 {} 张图片", pages.len());
        if let Some(ref ptx) = progress_tx {
            let _ = ptx.send((cached_count, total_pages));
        }

        let concurrent = self.config.threads_num;
        let (tx, mut rx) = tokio::sync::mpsc::channel(concurrent * 2);
        let client = self.ehentai.clone();

        // 获取图片链接时不要并行，避免触发反爬限制
        let getter = tokio::spawn(
            async move {
                for page in pages {
                    let rst = client.get_image_url(&page).await?;
                    info!("已解析：{}", page.page());
                    tx.send((page, rst)).await?;
                }
                Result::<()>::Ok(())
            }
            .in_current_span(),
        );

        // 依次将图片下载并上传到 r2，并插入 ImageEntity 和 PageEntity 记录
        let s3 = S3Uploader::new(&self.config.s3)?;
        let host = self.config.s3.host.clone();
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(30))
            .build()?;
        let uploader = tokio::spawn(
            async move {
                let mut done = cached_count;
                while let Some((page, (fileindex, url))) = rx.recv().await {
                    let suffix =
                        url.split('?').next().unwrap_or(&url).rsplit('.').next().unwrap_or("jpg");
                    if suffix.eq_ignore_ascii_case("gif") {
                        done += 1;
                        if let Some(ref ptx) = progress_tx {
                            let _ = ptx.send((done, total_pages));
                        }
                        continue;
                    }
                    let filename = format!("{}.{}", page.hash(), suffix);
                    let bytes = client.get(url).send().await?.bytes().await?;
                    debug!("已下载: {}", page.page());
                    s3.upload(&filename, &mut bytes.as_ref()).await?;
                    debug!("已上传: {}", page.page());
                    let url = format!("https://{}/{}", host, filename);
                    ImageEntity::create(fileindex, page.hash(), &url).await?;
                    PageEntity::create(page.gallery_id(), page.page(), fileindex).await?;
                    done += 1;
                    if let Some(ref ptx) = progress_tx {
                        let _ = ptx.send((done, total_pages));
                    }
                }
                Result::<()>::Ok(())
            }
            .in_current_span(),
        );

        tokio::try_join!(flatten(getter), flatten(uploader))?;

        Ok(())
    }

    /// 从数据库中读取某个画廊的所有图片，生成一篇 telegraph 文章
    /// 为了防止画廊被删除后无法更新，此处不应该依赖 EhGallery
    /// 当图片数量超过 MAX_IMAGES_PER_PAGE 时，会自动分页发布
    async fn publish_telegraph_article<T: GalleryInfo>(
        &self,
        gallery: &T,
    ) -> Result<telegraph_rs::Page> {
        let images = ImageEntity::get_by_gallery_id(gallery.url().id())
            .await?
            .into_iter()
            .map(|img| img.url())
            .collect::<Vec<_>>();
        let title = gallery.title_jp();
        self.publish_telegraph_urls(gallery, &images, &title).await
    }

    async fn publish_telegraph_urls<T: GalleryInfo>(
        &self,
        gallery: &T,
        image_urls: &[String],
        title: &str,
    ) -> Result<telegraph_rs::Page> {
        const MAX_IMAGES_PER_PAGE: usize = 200;

        if image_urls.len() <= MAX_IMAGES_PER_PAGE {
            // 图片数量不多，单页发布
            let mut html = String::new();
            if gallery.cover() != 0 && gallery.cover() < image_urls.len() {
                html.push_str(&format!(r#"<img src="{}">"#, image_urls[gallery.cover()]))
            }
            for url in image_urls {
                html.push_str(&format!(r#"<img src="{}">"#, url));
            }
            html.push_str(&format!("<p>图片总数：{}</p>", gallery.pages()));

            let node = html_to_node(&html);
            Ok(self.telegraph.create_page(title, &node, false).await?)
        } else {
            // 图片数量过多，分页发布
            let chunks: Vec<&[String]> = image_urls.chunks(MAX_IMAGES_PER_PAGE).collect();
            let total_parts = chunks.len();
            let mut pages: Vec<telegraph_rs::Page> = Vec::new();

            // 反向创建页面（从最后一页开始），以便在前面的页面中能链接到后面的页面
            for (i, chunk) in chunks.iter().enumerate().rev() {
                let part = i + 1;
                let mut html = String::new();

                // 首页添加封面
                if i == 0 && gallery.cover() != 0 && gallery.cover() < image_urls.len() {
                    html.push_str(&format!(r#"<img src="{}">"#, image_urls[gallery.cover()]));
                }

                // 添加本批次的图片
                for url in *chunk {
                    html.push_str(&format!(r#"<img src="{}">"#, url));
                }

                // 页面底部添加导航信息
                html.push_str(&format!(
                    "<p>第 {}/{} 部分 | 图片总数：{}</p>",
                    part,
                    total_parts,
                    gallery.pages()
                ));

                // 链接到下一页（如果存在）
                if let Some(next_page) = pages.last() {
                    html.push_str(&format!(r#"<p><a href="{}">下一部分 →</a></p>"#, next_page.url));
                }

                let page_title = format!("{} ({}/{})", title, part, total_parts);
                let node = html_to_node(&html);
                let page = self.telegraph.create_page(&page_title, &node, false).await?;
                pages.push(page);
            }

            // pages 是反向创建的，最后一个元素是第一页
            Ok(pages.pop().unwrap())
        }
    }

    /// 为画廊生成一条可供发送的 telegram 消息正文
    async fn create_message_text<T: GalleryInfo>(
        &self,
        gallery: &T,
        article: &str,
    ) -> Result<String> {
        self.create_message_text_with_prefix(gallery, article, None).await
    }

    /// 为画廊生成一条可供发送的 telegram 消息正文（支持可选标题前缀）
    pub async fn create_message_text_with_prefix<T: GalleryInfo>(
        &self,
        gallery: &T,
        article: &str,
        title_prefix: Option<&str>,
    ) -> Result<String> {
        // 首先，将 tag 翻译
        // 并整理成 namespace: #tag1 #tag2 #tag3 的格式
        let re = Regex::new("[-/· ]").unwrap();
        let tags = self.trans.trans_tags(gallery.tags());
        let mut text = String::new();
        for (ns, tag) in tags {
            let tag = tag
                .iter()
                .map(|s| format!("#{}", re.replace_all(s, "_")))
                .collect::<Vec<_>>()
                .join(" ");
            text.push_str(&format!("{}: {}\n", code_inline(&pad_left(&ns, 6)), tag))
        }

        let display_title = match title_prefix {
            Some(prefix) => format!("{}{}", prefix, gallery.title()),
            None => gallery.title(),
        };
        text.push_str(&format!(
            "{}: {}\n",
            code_inline("  预览"),
            link(article, &escape(&display_title)),
        ));
        text.push_str(&format!("{}: {}", code_inline("原始地址"), gallery.url().url()));

        Ok(text)
    }
}

async fn flatten<T>(handle: JoinHandle<Result<T>>) -> Result<T> {
    match handle.await {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(err)) => Err(err),
        Err(err) => bail!(err),
    }
}

impl ExloliUploader {
    /// 重新扫描并上传没有上传过但存在记录的画廊
    pub async fn reupload(&self, mut galleries: Vec<GalleryEntity>) -> Result<()> {
        if galleries.is_empty() {
            galleries = GalleryEntity::list_scans().await?;
        }
        for gallery in galleries.iter().rev() {
            if let Some(score) = PollEntity::get_by_gallery(gallery.id).await? {
                if score.score > 0.8 {
                    info!("尝试上传画廊：{}", gallery.url());
                    if let Err(err) = self.try_upload(&gallery.url(), true).await {
                        error!("上传失败：{}", err);
                    }
                    time::sleep(Duration::from_secs(60)).await;
                }
            }
        }
        Ok(())
    }

    /// 重新检测已上传过的画廊预览是否有效，并重新上传
    pub async fn recheck(&self, mut galleries: Vec<GalleryEntity>) -> Result<()> {
        if galleries.is_empty() {
            galleries = GalleryEntity::list_scans().await?;
        }
        for gallery in galleries.iter().rev() {
            let telegraph =
                TelegraphEntity::get(gallery.id).await?.ok_or(anyhow!("找不到 telegraph"))?;
            if let Some(msg) = MessageEntity::get_by_gallery(gallery.id).await? {
                info!("检测画廊：{}", gallery.url());
                if !self.check_telegraph(&telegraph.url).await? {
                    info!("重新上传预览：{}", gallery.url());
                    if let Err(err) = self.republish(gallery, &msg).await {
                        error!("上传失败：{}", err);
                    }
                    time::sleep(Duration::from_secs(60)).await;
                }
            }
            time::sleep(Duration::from_secs(1)).await;
        }
        Ok(())
    }
}
