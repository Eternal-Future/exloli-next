use anyhow::{Context, Result};
use teloxide::dispatching::DpHandlerDescription;
use teloxide::dptree::case;
use teloxide::prelude::*;
use teloxide::types::InlineKeyboardMarkup;
use teloxide::utils::html::{link, user_mention};
use tracing::info;

use super::utils::gallery_preview_url;
use crate::bot::filter::is_group_admin;
use crate::bot::handlers::{cmd_best_keyboard, cmd_best_text, poll_keyboard};
use crate::bot::utils::{CallbackData, ChallengeLocker, PublishLocker, RateLimiter};
use crate::bot::Bot;
use crate::config::Config;
use crate::database::{ChallengeHistory, GalleryEntity, PollEntity, VoteEntity};
use crate::ehentai::GalleryInfo;
use crate::tags::EhTagTransDB;
use crate::uploader::ExloliUploader;

pub fn callback_query_handler() -> Handler<'static, DependencyMap, Result<()>, DpHandlerDescription>
{
    dptree::entry()
        .branch(case![CallbackData::VoteForPoll(poll, option)].endpoint(callback_vote_for_poll))
        .branch(case![CallbackData::Challenge(id, artist)].endpoint(callback_challenge))
        .branch(case![CallbackData::PublishChannel(id)].endpoint(callback_publish_channel))
        .branch(case![CallbackData::CancelPublish(id)].endpoint(callback_cancel_publish))
        .endpoint(callback_change_page)
}

async fn callback_challenge(
    bot: Bot,
    query: CallbackQuery,
    trans: EhTagTransDB,
    locker: ChallengeLocker,
    cfg: Config,
    (id, artist): (i64, String),
) -> Result<()> {
    let message = query.message.context("消息过旧")?;
    info!("{}: <- challenge {} {}", query.from.id, id, artist);

    if let Some((gallery, page, answer)) = locker.get_challenge(id) {
        let success = answer == artist;
        let gallery_entity = GalleryEntity::get(gallery).await?.context("找不到画廊")?;
        let preview = gallery_preview_url(cfg.telegram.channel_id, gallery).await?;
        let poll = PollEntity::get_by_gallery(gallery).await?.context("找不到投票")?;
        ChallengeHistory::create(query.from.id.0 as i64, gallery, page, success, message.chat.id.0)
            .await?;

        let (stat_success, stat_total) =
            ChallengeHistory::answer_stats(query.from.id.0 as i64, message.chat.id.0).await?;

        let mention = user_mention(query.from.id.0 as i64, &query.from.full_name());
        let result = if success { "答对了！" } else { "答错了……" };
        let artist = trans.trans_raw("artist", &answer);
        let url = gallery_entity.url().url();
        let preview = link(&preview, &gallery_entity.title_jp.unwrap_or(gallery_entity.title));
        let score = poll.score * 100.;
        let rank = poll.rank().await? * 100.;

        let text = format!(
            "{mention} {result}，答案是 {artist}（{answer}）\n回答情况：{stat_success}/{stat_total}\n地址：{url}\n预览：{preview}\n评分：{score:.2}（{rank:.2}%）",
        );

        bot.edit_message_caption(message.chat.id, message.id).caption(text).await?;
    }
    Ok(())
}

async fn callback_vote_for_poll(
    bot: Bot,
    query: CallbackQuery,
    limiter: RateLimiter,
    (poll, option): (i64, i32),
) -> Result<()> {
    if let Some(d) = limiter.insert(query.from.id) {
        bot.answer_callback_query(query.id)
            .text(format!("操作频率过高，请等待 {} 秒后再试", d.as_secs()))
            .show_alert(true)
            .await?;
        return Ok(());
    }

    info!("用户投票：[{}] {} = {}", query.from.id, poll, option);

    let old_votes = PollEntity::get_vote(poll).await?;
    VoteEntity::create(query.from.id.0, poll, option).await?;
    let votes = PollEntity::get_vote(poll).await?;

    // 投票没有变化时不要更新，不然会报错 MessageNotModified
    if old_votes != votes {
        let score = PollEntity::update_score(poll).await?;
        info!("更新分数：{} = {}", poll, score);
        let sum = votes.iter().sum::<i32>();
        let keyboard = poll_keyboard(poll, &votes);
        let text = format!("当前 {} 人投票，{:.2} 分", sum, score * 100.);

        if let Some(message) = query.message {
            bot.edit_message_text(message.chat.id, message.id, text).reply_markup(keyboard).await?;
        }
    }

    bot.answer_callback_query(query.id).text("投票成功").await?;

    Ok(())
}

async fn callback_change_page(
    bot: Bot,
    query: CallbackQuery,
    callback: CallbackData,
    cfg: Config,
) -> Result<()> {
    let (from, to, offset) = match callback {
        CallbackData::PrevPage(from, to, offset) => (from, to, offset - 1),
        CallbackData::NextPage(from, to, offset) => (from, to, offset + 1),
        _ => unreachable!(),
    };
    let text = cmd_best_text(from, to, offset, cfg.telegram.channel_id).await?;
    let keyboard = cmd_best_keyboard(from, to, offset);

    if let Some(message) = query.message {
        bot.edit_message_text(message.chat.id, message.id, text)
            .reply_markup(keyboard)
            .disable_web_page_preview(true)
            .await?;
    }

    Ok(())
}

async fn callback_publish_channel(
    bot: Bot,
    query: CallbackQuery,
    cfg: Config,
    uploader: ExloliUploader,
    publish_locker: PublishLocker,
    id: i64,
) -> Result<()> {
    if !is_group_admin(&bot, &cfg, query.from.id).await {
        bot.answer_callback_query(query.id).text("仅管理员可以发布到频道").show_alert(true).await?;
        return Ok(());
    }

    let Some(pending) = publish_locker.take(id) else {
        bot.answer_callback_query(query.id).text("该发布请求已处理或已过期").await?;
        if let Some(message) = query.message {
            let _ = bot
                .edit_message_reply_markup(message.chat.id, message.id)
                .reply_markup(InlineKeyboardMarkup::default())
                .await;
        }
        return Ok(());
    };

    info!("{}: 确认发布画廊 {} 到频道", query.from.id, pending.gallery.url);

    match uploader
        .publish_to_channel(
            &pending.gallery,
            &pending.article_url,
            pending.title_prefix.as_deref(),
            pending.save_to_db,
        )
        .await
    {
        Ok(_) => {
            if let Some(message) = query.message {
                let updated_text = format!("{}\n\n✅ 已发布到频道", pending.reply_html);
                let _ = bot
                    .edit_message_text(message.chat.id, message.id, updated_text)
                    .reply_markup(InlineKeyboardMarkup::default())
                    .await;
            }
            bot.answer_callback_query(query.id).text("已发布到频道").await?;
        }
        Err(err) => {
            publish_locker.restore(id, pending);
            bot.answer_callback_query(query.id)
                .text(format!("发布失败：{}", err))
                .show_alert(true)
                .await?;
        }
    }

    Ok(())
}

async fn callback_cancel_publish(
    bot: Bot,
    query: CallbackQuery,
    cfg: Config,
    publish_locker: PublishLocker,
    id: i64,
) -> Result<()> {
    if !is_group_admin(&bot, &cfg, query.from.id).await {
        bot.answer_callback_query(query.id).text("仅管理员可操作").show_alert(true).await?;
        return Ok(());
    }

    publish_locker.take(id);
    if let Some(message) = query.message {
        let _ = bot
            .edit_message_reply_markup(message.chat.id, message.id)
            .reply_markup(InlineKeyboardMarkup::default())
            .await;
    }
    bot.answer_callback_query(query.id).text("已取消发布到频道").await?;
    Ok(())
}
