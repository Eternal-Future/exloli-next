use anyhow::{anyhow, Result};
use chrono::{Duration, Utc};
use once_cell::sync::Lazy;
use regex::Regex;
use reqwest::Url;
use teloxide::prelude::*;
use teloxide::types::{
    InlineKeyboardButton, InlineKeyboardButtonKind, InlineKeyboardMarkup, MessageEntityKind,
    MessageId, Recipient,
};
use teloxide::utils::html::link;

use crate::bot::utils::CallbackData;
use crate::database::{ChallengeView, GalleryEntity, MessageEntity, TelegraphEntity};
use crate::ehentai::{EhGalleryUrl, GalleryInfo};
use crate::tags::EhTagTransDB;

pub fn cmd_challenge_keyboard(
    id: i64,
    challenge: &[ChallengeView],
    trans: &EhTagTransDB,
) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(challenge.iter().map(|g| {
        vec![InlineKeyboardButton::callback(
            format!("{}（{}）", trans.trans_raw("artist", &g.artist), &g.artist),
            CallbackData::Challenge(id, g.artist.clone()).pack(),
        )]
    }))
}

pub async fn cmd_best_text(
    start: i32,
    end: i32,
    offset: i32,
    channel: Recipient,
) -> Result<String> {
    let start = Utc::now().date_naive() - Duration::days(start as i64);
    let end = Utc::now().date_naive() - Duration::days(end as i64);

    let mut text = format!("最近 {start} ~ {end} 天的本子排名（{offset}）");

    for (score, title, gid) in GalleryEntity::list(start, end, 20, offset).await? {
        let url = gallery_preview_url(channel.clone(), gid).await?;
        text.push_str(&format!("\n<code>{:.2}</code> - {}", score * 100., link(&url, &title),));
    }

    Ok(text)
}

pub fn cmd_best_keyboard(from: i32, to: i32, offset: i32) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback("<", CallbackData::PrevPage(from, to, offset).pack()),
        InlineKeyboardButton::callback(">", CallbackData::NextPage(from, to, offset).pack()),
    ]])
}

pub fn url_of(channel: Recipient, id: i32) -> Url {
    match channel {
        Recipient::Id(chat_id) => Message::url_of(chat_id, None, MessageId(id)).unwrap(),
        Recipient::ChannelUsername(username) => {
            Message::url_of(ChatId(-1000000000000), Some(&username[1..]), MessageId(id)).unwrap()
        }
    }
}

pub fn poll_keyboard(poll_id: i64, votes: &[i32; 5]) -> InlineKeyboardMarkup {
    let sum = votes.iter().sum::<i32>();
    let votes: Box<dyn Iterator<Item = f32>> = if sum == 0 {
        Box::new([0.].iter().cloned().cycle())
    } else {
        Box::new(votes.iter().map(|&i| i as f32 / sum as f32 * 100.))
    };

    let options = ["我瞎了", "不咋样", "还行吧", "不错哦", "太棒了"]
        .iter()
        .zip(votes)
        .enumerate()
        .map(|(idx, (name, vote))| {
            vec![InlineKeyboardButton::new(
                format!("{:.0}% {}", vote, name),
                InlineKeyboardButtonKind::CallbackData(
                    CallbackData::VoteForPoll(poll_id, (idx + 1) as i32).pack(),
                ),
            )]
        })
        .collect::<Vec<_>>();

    InlineKeyboardMarkup::new(options)
}

pub async fn gallery_preview_url(channel_id: Recipient, gallery_id: i32) -> Result<String> {
    if let Some(msg) = MessageEntity::get_by_gallery(gallery_id).await? {
        return Ok(url_of(channel_id, msg.id).to_string());
    }
    if let Some(telehraph) = TelegraphEntity::get(gallery_id).await? {
        return Ok(telehraph.url);
    }
    Err(anyhow!("找不到画廊"))
}

pub fn publish_confirm_keyboard(id: i64) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback("📢 发布到频道", CallbackData::PublishChannel(id).pack()),
        InlineKeyboardButton::callback("❌ 仅保留此处", CallbackData::CancelPublish(id).pack()),
    ]])
}

pub fn extract_gallery_url_from_text(text: &str) -> Option<EhGalleryUrl> {
    static RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r"https://e[-x]hentai\.org/g/\d+/[0-9a-fA-F]+/?(?:#\d+)?").unwrap()
    });
    RE.find(text).and_then(|m| m.as_str().parse().ok())
}

/// 从被回复的频道转发消息或普通消息中解析 E 站画廊链接
pub async fn resolve_gallery_url_from_reply(reply: &Message) -> Result<Option<EhGalleryUrl>> {
    // 1. 优先通过频道转发消息 ID 从数据库反查画廊
    if let Some(fwd_msg_id) = reply.forward_from_message_id() {
        if let Some(gallery) = GalleryEntity::get_by_msg(fwd_msg_id).await? {
            return Ok(Some(gallery.url()));
        }
    }

    // 2. 检查消息实体中的超链接（TextLink）
    for entities in [reply.entities(), reply.caption_entities()].into_iter().flatten() {
        for entity in entities {
            if let MessageEntityKind::TextLink { url } = &entity.kind {
                if let Some(parsed) = extract_gallery_url_from_text(url.as_str()) {
                    return Ok(Some(parsed));
                }
            }
        }
    }

    // 3. 回退到纯文本与媒体标题正则匹配
    for content in [reply.text(), reply.caption()].into_iter().flatten() {
        if let Some(parsed) = extract_gallery_url_from_text(content) {
            return Ok(Some(parsed));
        }
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::extract_gallery_url_from_text;

    #[test]
    fn extracts_eh_and_ex_gallery_urls_from_message_text() {
        let ex_text = "标签: #测试\n原始地址: https://exhentai.org/g/2549143/16b1b7bab0/";
        let ex = extract_gallery_url_from_text(ex_text).unwrap();
        assert_eq!(ex.id(), 2549143);
        assert_eq!(ex.token(), "16b1b7bab0");

        let eh_text = "查看 https://e-hentai.org/g/123456/abcdef0123/ 谢谢";
        let eh = extract_gallery_url_from_text(eh_text).unwrap();
        assert_eq!(eh.id(), 123456);
        assert_eq!(eh.token(), "abcdef0123");

        assert!(extract_gallery_url_from_text("没有链接的消息").is_none());
    }
}
