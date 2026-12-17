use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use rand::prelude::*;
use reqwest::Url;
use teloxide::dispatching::DpHandlerDescription;
use teloxide::dptree::case;
use teloxide::prelude::*;
use teloxide::types::{InputFile, MessageId};
use teloxide::utils::command::BotCommands;
use teloxide::utils::html::{code_inline, escape};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::bot::command::{AdminCommand, PublicCommand};
use crate::bot::filter::is_group_admin;
use crate::bot::handlers::{
    cmd_best_keyboard, cmd_best_text, cmd_challenge_keyboard, gallery_preview_url,
    publish_confirm_keyboard, resolve_gallery_url_from_reply,
};
use crate::bot::scheduler::Scheduler;
use crate::bot::utils::{ChallengeLocker, ChallengeProvider, PendingPublish, PublishLocker};
use crate::bot::Bot;
use crate::config::Config;
use crate::database::{GalleryEntity, MessageEntity, PollEntity};
use crate::ehentai::{EhGalleryUrl, GalleryInfo};
use crate::tags::EhTagTransDB;
use crate::translator::SaberTranslatorClient;
use crate::uploader::ExloliUploader;
use crate::{reply_to, try_with_reply};

pub fn public_command_handler(
    _config: Config,
) -> Handler<'static, DependencyMap, Result<()>, DpHandlerDescription> {
    teloxide::filter_command::<PublicCommand, _>()
        .branch(case![PublicCommand::Query(gallery)].endpoint(cmd_query))
        .branch(case![PublicCommand::Ping].endpoint(cmd_ping))
        .branch(case![PublicCommand::Update(url)].endpoint(cmd_update))
        .branch(case![PublicCommand::Best(from, to)].endpoint(cmd_best))
        .branch(case![PublicCommand::Challenge].endpoint(cmd_challenge))
        .branch(case![PublicCommand::Upload(gallery)].endpoint(cmd_upload))
        .branch(case![PublicCommand::Get(gallery)].endpoint(cmd_get))
        .branch(case![PublicCommand::Translate(url)].endpoint(cmd_translate))
        .branch(case![PublicCommand::Help].endpoint(cmd_help))
}

async fn cmd_help(bot: Bot, msg: Message) -> Result<()> {
    let me = bot.get_me().await?;
    let public_help = PublicCommand::descriptions().username_from_me(&me);
    let admin_help = AdminCommand::descriptions().username_from_me(&me);
    let text = format!("管理员指令：\n{}\n\n公共指令：\n{}", admin_help, public_help);
    reply_to!(bot, msg, escape(&text)).await?;
    Ok(())
}

async fn cmd_upload(
    bot: Bot,
    msg: Message,
    uploader: ExloliUploader,
    gallery: EhGalleryUrl,
) -> Result<()> {
    info!("{}: /upload {}", msg.from().unwrap().id, gallery);
    if GalleryEntity::get(gallery.id()).await?.is_none() {
        reply_to!(bot, msg, "非管理员只能上传存在上传记录的画廊").await?;
    } else {
        try_with_reply!(bot, msg, uploader.try_upload(&gallery, true).await);
    }
    Ok(())
}

#[derive(Clone)]
struct ProgressReporter {
    bot: Bot,
    chat_id: ChatId,
    msg_id: MessageId,
    state: Arc<Mutex<(String, Option<Instant>)>>,
}

impl ProgressReporter {
    fn new(bot: Bot, chat_id: ChatId, msg_id: MessageId) -> Self {
        Self { bot, chat_id, msg_id, state: Arc::new(Mutex::new((String::new(), None))) }
    }

    async fn report(&self, status: String, force: bool) {
        const MIN_EDIT_INTERVAL: Duration = Duration::from_millis(2500);
        {
            let mut guard = self.state.lock().await;
            if guard.0 == status {
                return;
            }
            if !force {
                if let Some(last) = guard.1 {
                    if last.elapsed() < MIN_EDIT_INTERVAL {
                        return;
                    }
                }
            }
            guard.0 = status.clone();
            guard.1 = Some(Instant::now());
        }
        if let Err(err) =
            self.bot.edit_message_text(self.chat_id, self.msg_id, escape(&status)).await
        {
            warn!("更新进度消息失败: {}", err);
        }
    }
}

async fn cmd_get(
    bot: Bot,
    msg: Message,
    cfg: Config,
    uploader: ExloliUploader,
    publish_locker: PublishLocker,
    gallery: EhGalleryUrl,
) -> Result<()> {
    let user_id = msg.from().context("无法获取发送者信息")?.id;
    info!("{}: /get {}", user_id, gallery);

    let reply = reply_to!(bot, msg, "⏳ 正在准备获取画廊……").await?;
    let reporter = ProgressReporter::new(bot.clone(), msg.chat.id, reply.id);

    let result = uploader
        .fetch_and_publish_telegraph(&gallery, move |status, force| {
            let reporter = reporter.clone();
            async move {
                reporter.report(status, force).await;
            }
        })
        .await;

    match result {
        Ok((eh_gallery, article_url)) => {
            let text =
                uploader.create_message_text_with_prefix(&eh_gallery, &article_url, None).await?;
            if is_group_admin(&bot, &cfg, user_id).await {
                let publish_id = publish_locker.add(PendingPublish {
                    gallery: eh_gallery,
                    article_url,
                    title_prefix: None,
                    save_to_db: true,
                    reply_html: text.clone(),
                });
                let keyboard = publish_confirm_keyboard(publish_id);
                bot.edit_message_text(msg.chat.id, reply.id, text).reply_markup(keyboard).await?;
            } else {
                bot.edit_message_text(msg.chat.id, reply.id, text).await?;
            }
        }
        Err(err) => {
            bot.edit_message_text(
                msg.chat.id,
                reply.id,
                format!("❌ 获取失败：{}", escape(&err.to_string())),
            )
            .await?;
        }
    }

    Ok(())
}

async fn cmd_translate(
    bot: Bot,
    msg: Message,
    cfg: Config,
    uploader: ExloliUploader,
    translator: SaberTranslatorClient,
    publish_locker: PublishLocker,
    url: String,
) -> Result<()> {
    let user_id = msg.from().context("无法获取发送者信息")?.id;
    info!("{}: /translate {}", user_id, url);

    if !translator.is_enabled() {
        reply_to!(bot, msg, "翻译服务未启用，请在 config.toml 的 [translator] 中配置 Modal 端点")
            .await?;
        return Ok(());
    }

    let trimmed = url.trim();
    let gallery_url = if !trimmed.is_empty() {
        match trimmed.parse::<EhGalleryUrl>() {
            Ok(parsed) => parsed,
            Err(_) => {
                reply_to!(bot, msg, "画廊链接格式无效，请提供有效的 E-Hentai / ExHentai 画廊链接")
                    .await?;
                return Ok(());
            }
        }
    } else {
        match msg.reply_to_message() {
            Some(replied) => match resolve_gallery_url_from_reply(replied).await? {
                Some(parsed) => parsed,
                None => {
                    reply_to!(
                        bot,
                        msg,
                        "未能从回复的消息中找到 E 站画廊链接，请直接附带链接或回复包含画廊链接的频道消息"
                    )
                    .await?;
                    return Ok(());
                }
            },
            None => {
                reply_to!(
                    bot,
                    msg,
                    "请提供 E 站画廊链接，或在群组中回复频道消息后再使用 /translate"
                )
                .await?;
                return Ok(());
            }
        }
    };

    let status_msg = reply_to!(bot, msg, "⏳ 正在准备 Saber-Translator 翻译任务……").await?;
    let reporter = ProgressReporter::new(bot.clone(), msg.chat.id, status_msg.id);

    let result = uploader
        .translate_and_publish_telegraph(&gallery_url, &translator, move |status, force| {
            let reporter = reporter.clone();
            async move {
                reporter.report(status, force).await;
            }
        })
        .await;

    match result {
        Ok((eh_gallery, article_url, translated_count)) => {
            let mut text = uploader
                .create_message_text_with_prefix(&eh_gallery, &article_url, Some("[ST自动翻译]"))
                .await?;
            text.push_str(&format!(
                "\n{}: {}/{} 页",
                code_inline("已译页数"),
                translated_count,
                eh_gallery.pages.len()
            ));

            if is_group_admin(&bot, &cfg, user_id).await {
                let publish_id = publish_locker.add(PendingPublish {
                    gallery: eh_gallery,
                    article_url,
                    title_prefix: Some("[ST自动翻译]".to_string()),
                    save_to_db: false,
                    reply_html: text.clone(),
                });
                let keyboard = publish_confirm_keyboard(publish_id);
                bot.edit_message_text(msg.chat.id, status_msg.id, text)
                    .reply_markup(keyboard)
                    .await?;
            } else {
                bot.edit_message_text(msg.chat.id, status_msg.id, text).await?;
            }
        }
        Err(err) => {
            bot.edit_message_text(
                msg.chat.id,
                status_msg.id,
                format!("❌ 翻译失败：{}", escape(&err.to_string())),
            )
            .await?;
        }
    }

    Ok(())
}

async fn cmd_challenge(
    bot: Bot,
    msg: Message,
    trans: EhTagTransDB,
    locker: ChallengeLocker,
    scheduler: Scheduler,
    challange_provider: ChallengeProvider,
) -> Result<()> {
    info!("{}: /challenge", msg.from().unwrap().id);
    let mut challenge = challange_provider.get_challenge().await.unwrap();
    let answer = challenge[0].clone();
    challenge.shuffle(&mut thread_rng());
    let url = format!("https://telegra.ph{}", answer.url);
    let id = locker.add_challenge(answer.id, answer.page, answer.artist.clone());
    let keyboard = cmd_challenge_keyboard(id, &challenge, &trans);
    let reply = bot
        .send_photo(msg.chat.id, InputFile::url(url.parse()?))
        .caption("上述图片来自下列哪位作者的本子？")
        .reply_markup(keyboard)
        .reply_to_message_id(msg.id)
        .await?;
    if !msg.chat.is_private() {
        scheduler.delete_msg(msg.chat.id, msg.id, 120);
        scheduler.delete_msg(msg.chat.id, reply.id, 120);
    }
    Ok(())
}

async fn cmd_best(
    bot: Bot,
    msg: Message,
    (end, start): (u16, u16),
    cfg: Config,
    scheduler: Scheduler,
) -> Result<()> {
    info!("{}: /best {} {}", msg.from().unwrap().id, end, start);
    let text = cmd_best_text(start as i32, end as i32, 0, cfg.telegram.channel_id).await?;
    let keyboard = cmd_best_keyboard(start as i32, end as i32, 0);
    let reply =
        reply_to!(bot, msg, text).reply_markup(keyboard).disable_web_page_preview(true).await?;
    if !msg.chat.is_private() {
        scheduler.delete_msg(msg.chat.id, msg.id, 120);
        scheduler.delete_msg(msg.chat.id, reply.id, 120);
    }
    Ok(())
}

async fn cmd_update(bot: Bot, msg: Message, uploader: ExloliUploader, url: String) -> Result<()> {
    info!("{}: /update {}", msg.from().unwrap().id, url);
    let msg_id = if url.is_empty() {
        msg.reply_to_message()
            .and_then(|msg| msg.forward_from_message_id())
            .ok_or(anyhow!("Invalid URL"))?
    } else {
        Url::parse(&url)?
            .path_segments()
            .and_then(|p| p.last())
            .and_then(|id| id.parse::<i32>().ok())
            .ok_or(anyhow!("Invalid URL"))?
    };
    let msg_entity = MessageEntity::get(msg_id).await?.ok_or(anyhow!("Message not found"))?;
    let gl_entity =
        GalleryEntity::get(msg_entity.gallery_id).await?.ok_or(anyhow!("Gallery not found"))?;

    let reply = reply_to!(bot, msg, "更新中……").await?;

    // 调用 rescan_gallery 把失效画廊重新上传
    uploader.recheck(vec![gl_entity.clone()]).await?;
    // 看一下有没有 tag 或者标题需要更新
    uploader.try_update(&gl_entity.url(), false).await?;
    bot.edit_message_text(msg.chat.id, reply.id, "更新完成").await?;

    Ok(())
}

async fn cmd_ping(bot: Bot, msg: Message, scheduler: Scheduler) -> Result<()> {
    info!("{}: /ping", msg.from().unwrap().id);
    let reply = reply_to!(bot, msg, "pong~").await?;
    if !msg.chat.is_private() {
        scheduler.delete_msg(msg.chat.id, msg.id, 120);
        scheduler.delete_msg(msg.chat.id, reply.id, 120);
    }
    Ok(())
}

async fn cmd_query(bot: Bot, msg: Message, cfg: Config, gallery: EhGalleryUrl) -> Result<()> {
    info!("{}: /query {}", msg.from().unwrap().id, gallery);
    match GalleryEntity::get(gallery.id()).await? {
        Some(gallery) => {
            let poll = PollEntity::get_by_gallery(gallery.id).await?.context("找不到投票")?;
            let preview = gallery_preview_url(cfg.telegram.channel_id, gallery.id).await?;
            let url = gallery.url().url();
            reply_to!(
                bot,
                msg,
                format!(
                    "消息：{preview}\n地址：{url}\n评分：{:.2}（{:.2}）",
                    poll.score * 100.,
                    poll.rank().await? * 100.
                )
            )
            .await?;
        }
        None => {
            reply_to!(bot, msg, "未找到").await?;
        }
    }
    Ok(())
}
