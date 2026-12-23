//! 메시지/버튼 처리: 접근 제어, 단일 변환, 팩 작업 관리.
use std::collections::HashMap;
use std::sync::Arc;

use teloxide::prelude::*;
use teloxide::types::{
    CallbackQuery, ChatAction, ChatId, InlineKeyboardButton, InlineKeyboardMarkup, InputFile,
    InputMedia, InputMediaDocument, Message, MessageEntity, MessageEntityKind, MessageId, UserId,
};
use teloxide::RequestError;
use tokio::sync::{watch, Mutex, Semaphore};
use tokio::task::JoinHandle;

use crate::config::Config;
use crate::convert::{convert_file, detect_format, ConvertOptions, StickerFormat};
use crate::create::{parse_create_input, run_create_job, CreateRefusal, CreateRequest};
use crate::options::{
    apply_opt_value, option_keyboard, pack_option_keyboard, parse_opt_data, parse_pack_opt_data,
    OptEntry, OptionStore, PackOptEntry,
};
use crate::pack::{
    download_to, pack_button_data, parse_pack_input, run_pack_job, spec_of, with_retry, PackLimits,
    StickerSpec,
};

pub const USAGE: &str = "스티커 변환 봇입니다.\n\n\
• 스티커 1장: 스티커를 보내면 PNG/GIF 문서로 돌려줍니다.\n\
• 결과 메시지의 옵션 버튼으로 해상도·프레임·색을 바꿔 재변환합니다.\n\
• 팩 전체: 팩 링크(https://t.me/addstickers/<이름>), tg:// 링크, \
또는 팩 이름만 보내면 ZIP으로 묶어 줍니다.\n\
• 파일 직접 전송: .webp / .webm / .tgs 문서를 보내도 변환합니다.\n\
• 커스텀 이모지가 든 메시지를 보내면 이모지 스티커도 변환합니다.
• /create <주소>: 디시콘·카카오 이모티콘 주소로 새 스티커 팩을 만듭니다.
  예: /create https://dccon.dcinside.com/#178070
  예: /create https://e.kakao.com/t/comforting-green
  아카콘(arca.live)은 지원하지 않습니다.";

pub struct JobHandle {
    pub task: JoinHandle<()>,
    pub cancel_tx: watch::Sender<bool>,
}

pub struct AppState {
    pub config: Config,
    pub jobs: Mutex<HashMap<u64, JobHandle>>,
    pub dl_sem: Arc<Semaphore>,
    pub cv_sem: Arc<Semaphore>,
    /// 팩 이름 접미사 `_by_<봇>`용. main에서 getMe 결과로 덮어쓴다.
    pub bot_username: String,
    /// 단일 변환 옵션 버튼 상태 보관.
    pub opt_store: Mutex<OptionStore<OptEntry>>,
    /// 팩 전체 옵션 버튼 상태 보관. 단일과 별도라 섞이지 않는다.
    pub pack_opt_store: Mutex<OptionStore<PackOptEntry>>,
    /// 작업 시작 구간(검사→등록) 직렬화. 없으면 연타 시 두 작업이 같이 통과한다.
    pub start_lock: Mutex<()>,
}

impl AppState {
    pub fn new(config: Config) -> Self {
        let dl = config.download_concurrency;
        let cv = config.convert_concurrency;
        Self {
            config,
            jobs: Mutex::new(HashMap::new()),
            dl_sem: Arc::new(Semaphore::new(dl)),
            cv_sem: Arc::new(Semaphore::new(cv)),
            bot_username: "packpeel_bot".into(),
            opt_store: Mutex::new(OptionStore::new()),
            pack_opt_store: Mutex::new(OptionStore::new()),
            start_lock: Mutex::new(()),
        }
    }

    fn allowed(&self, user: &teloxide::types::User) -> bool {
        self.config.allowed_user_ids.contains(&user.id.0)
    }

    fn limits(&self) -> PackLimits {
        PackLimits {
            tgs_fps: self.config.tgs_fps,
            convert_timeout_secs: self.config.convert_timeout_secs,
            max_file_bytes: self.config.max_file_bytes,
            split_bytes: self.config.zip_split_bytes,
            dl_sem: self.dl_sem.clone(),
            cv_sem: self.cv_sem.clone(),
            // 팩 ZIP 전송은 flood 표시 없이 기존 동작 그대로 둔다.
            flood_tx: None,
            convert_opts: ConvertOptions::default(),
        }
    }
}

async fn send_file(
    bot: &Bot,
    chat: ChatId,
    path: &std::path::Path,
    caption: Option<String>,
) -> Result<(), RequestError> {
    let send = || async {
        let mut req = bot.send_document(chat, InputFile::file(path));
        if let Some(c) = &caption {
            req = req.caption(c.clone());
        }
        req.await
    };
    with_retry("sendDocument", send).await.map(|_| ())
}

/// 단일 결과 전송: PNG·GIF 모두 문서로 하나만 보낸다.
/// 사진/애니메이션으로 보내면 투명 배경이 눌리고, 스티커로 보내면
/// 맥 앱에서 저장할 때 확장자 없는 .file로 떨어진다.
async fn send_result(
    bot: &Bot,
    chat: ChatId,
    path: &std::path::Path,
    fmt: StickerFormat,
) -> Result<MessageId, RequestError> {
    let _ = fmt;
    let send = || async {
        bot.send_document(chat, InputFile::file(path))
            .disable_content_type_detection(true)
            .await
            .map(|m| m.id)
    };
    match with_retry("sendResult", send).await {
        Ok(id) => Ok(id),
        Err(e) => {
            tracing::warn!("결과 전송 실패, 문서로 폴백: {e}");
            send_file(bot, chat, path, None).await.map(|_| MessageId(0))
        }
    }
}

/// 성공 판정 직후 원본 메시지를 비동기로 지운다. 삭제 실패는 무시한다(로그만).
fn spawn_delete(bot: &Bot, chat: ChatId, msg_id: MessageId) {
    let del_bot = bot.clone();
    tokio::spawn(async move {
        if let Err(e) = del_bot.delete_message(chat, msg_id).await {
            tracing::debug!("원본 메시지 삭제 실패(무시): {e}");
        }
    });
}

async fn convert_and_reply(
    bot: &Bot,
    state: &AppState,
    chat: ChatId,
    reply_to: MessageId,
    user_id: UserId,
    spec: &StickerSpec,
    set_name: Option<&str>,
) -> bool {
    // 변환이 끝날 때까지 "파일 업로드 중" 표시를 유지한다(5초마다 만료).
    let action_bot = bot.clone();
    let action = tokio::spawn(async move {
        loop {
            action_bot
                .send_chat_action(chat, ChatAction::UploadDocument)
                .await
                .ok();
            tokio::time::sleep(std::time::Duration::from_secs(4)).await;
        }
    });
    let ok = convert_and_reply_inner(bot, state, chat, reply_to, user_id, spec, set_name).await;
    action.abort();
    ok
}

async fn convert_and_reply_inner(
    bot: &Bot,
    state: &AppState,
    chat: ChatId,
    reply_to: MessageId,
    user_id: UserId,
    spec: &StickerSpec,
    set_name: Option<&str>,
) -> bool {
    let _tmp = match tempfile::tempdir() {
        Ok(t) => t,
        Err(e) => {
            bot.send_message(chat, format!("임시 디렉터리를 만들 수 없습니다: {e}"))
                .await
                .ok();
            return false;
        }
    };
    let tmpdir = _tmp.path();
    let raw_path = tmpdir.join("src.bin");
    if let Err(note) = download_to(bot, &spec.file_id, &raw_path, state.config.max_file_bytes).await
    {
        bot.send_message(chat, format!("다운로드 실패: {note}"))
            .await
            .ok();
        let _ = reply_to;
        return false;
    }
    let head = tokio::fs::read(&raw_path).await.unwrap_or_default();
    let head: &[u8] = &head[..head.len().min(128)];
    let fmt = match detect_format(head, spec.is_animated, spec.is_video) {
        Some(f) => f,
        None => {
            bot.send_message(
                chat,
                "알 수 없는 형식입니다. 스티커 원본을 그대로 보내주세요.",
            )
            .await
            .ok();
            return false;
        }
    };
    // 움직임 판정과 GIF 변환을 한 번의 디코딩으로 끝낸다.
    // 실제 형식(outcome.fmt)이 정적이면 PNG가 나온다.
    // 단일 변환 기본값: 해상도 256, 프레임 원본, 색 256.
    let opts = ConvertOptions {
        max_side: 256,
        ..ConvertOptions::default()
    };
    let outcome = match convert_file(
        &raw_path,
        &tmpdir.join("sticker"),
        fmt,
        &opts,
        state.config.tgs_fps,
        state.config.convert_timeout_secs,
        tmpdir,
    )
    .await
    {
        Ok(o) => o,
        Err(e) => {
            tracing::info!("단일 변환 실패 fmt={} err={e}", fmt.as_str());
            bot.send_message(chat, format!("변환에 실패했습니다: {e}"))
                .await
                .ok();
            return false;
        }
    };
    let fmt = outcome.fmt;
    let out_path = outcome.path;
    tracing::info!(
        "단일 변환 fmt={} is_animated={} is_video={}",
        fmt.as_str(),
        spec.is_animated,
        spec.is_video
    );
    let mut caption = spec.emoji.clone();
    // 프리미엄 이펙트: 별도 TGS. 있으면 함께 보내고, 없으면 캡션에 적는다.
    let mut effect_note = String::new();
    if let Some(prem_id) = &spec.premium_file_id {
        let prem_raw = tmpdir.join("premium.bin");
        match download_to(bot, prem_id, &prem_raw, state.config.max_file_bytes).await {
            Ok(()) => {
                match convert_file(
                    &prem_raw,
                    &tmpdir.join("effect"),
                    StickerFormat::Tgs,
                    &ConvertOptions::default(),
                    state.config.tgs_fps,
                    state.config.convert_timeout_secs,
                    tmpdir,
                )
                .await
                {
                    Ok(prem) => {
                        let prem_out = prem.path;
                        if send_file(bot, chat, &prem_out, Some("프리미엄 이펙트".into()))
                            .await
                            .is_err()
                        {
                            effect_note = " (이펙트 전송 실패)".into();
                        }
                    }
                    Err(_) => effect_note = " (이펙트 제외)".into(),
                }
            }
            Err(_) => effect_note = " (이펙트 제외)".into(),
        }
    }
    caption.push_str(&effect_note);
    let cap = if caption.is_empty() {
        None
    } else {
        Some(caption)
    };
    let _ = cap;
    let result_id = match send_result(bot, chat, &out_path, fmt).await {
        Ok(id) => id,
        Err(_) => {
            bot.send_message(chat, "전송에 실패했습니다. 잠시 후 다시 시도해 주세요.")
                .await
                .ok();
            return false;
        }
    };
    send_option_message(
        bot,
        state,
        chat,
        user_id,
        &spec.file_id,
        fmt,
        &spec.emoji,
        result_id,
        set_name,
        &opts,
    )
    .await;
    true
}

/// 옵션 버튼 메시지를 보낸다. 원본 보관 상태를 만들고 키보드를 붙인다.
/// 팩 버튼이 있으면 같은 메시지에 함께 둔다.
#[allow(clippy::too_many_arguments)]
async fn send_option_message(
    bot: &Bot,
    state: &AppState,
    chat: ChatId,
    user_id: UserId,
    file_id: &teloxide::types::FileId,
    fmt: StickerFormat,
    emoji: &str,
    result_id: MessageId,
    set_name: Option<&str>,
    opts: &ConvertOptions,
) {
    let pack_data = set_name.and_then(pack_button_data);
    let mut store = state.opt_store.lock().await;
    let token = store.insert(OptEntry {
        owner: user_id.0,
        file_id: file_id.clone(),
        fmt,
        emoji: emoji.to_string(),
        set_name: set_name.map(str::to_string),
        opts: *opts,
        busy: false,
        result_msg_id: Some(result_id.0),
        created: std::time::Instant::now(),
    });
    drop(store);
    let kb = option_keyboard(fmt, opts, &token, pack_data.as_deref());
    let mut text = String::from("옵션을 눌러 재변환합니다.");
    if let Some(name) = set_name {
        if pack_data.is_none() {
            text.push_str(&format!(
                "\n이 스티커의 팩: {name}\n팩 이름이 길어 버튼을 만들 수 없습니다. 팩 링크를 보내주세요."
            ));
        }
    }
    bot.send_message(chat, text).reply_markup(kb).await.ok();
}

/// 옵션 버튼으로 재변환한다. 원본을 다시 다운로드해서 수행한다.
/// 성공 시 `true` (호출자가 저장된 옵션을 갱신한다).
#[allow(clippy::too_many_arguments)]
async fn reconvert_and_send(
    bot: &Bot,
    state: &AppState,
    chat: ChatId,
    token: &str,
    file_id: &teloxide::types::FileId,
    fmt: StickerFormat,
    set_name: Option<&str>,
    opts: &ConvertOptions,
    replace_id: Option<MessageId>,
) -> Option<(MessageId, StickerFormat)> {
    // 재변환 중에도 "파일 업로드 중" 표시를 유지한다.
    let action_bot = bot.clone();
    let action = tokio::spawn(async move {
        loop {
            action_bot
                .send_chat_action(chat, ChatAction::UploadDocument)
                .await
                .ok();
            tokio::time::sleep(std::time::Duration::from_secs(4)).await;
        }
    });
    let new_id =
        reconvert_and_send_inner(bot, state, chat, file_id, fmt, set_name, opts, replace_id).await;
    action.abort();
    let _ = token;
    new_id
}

#[allow(clippy::too_many_arguments)]
async fn reconvert_and_send_inner(
    bot: &Bot,
    state: &AppState,
    chat: ChatId,
    file_id: &teloxide::types::FileId,
    fmt: StickerFormat,
    set_name: Option<&str>,
    opts: &ConvertOptions,
    replace_id: Option<MessageId>,
) -> Option<(MessageId, StickerFormat)> {
    let _tmp = match tempfile::tempdir() {
        Ok(t) => t,
        Err(e) => {
            bot.send_message(chat, format!("임시 디렉터리를 만들 수 없습니다: {e}"))
                .await
                .ok();
            return None;
        }
    };
    let tmpdir = _tmp.path();
    let raw_path = tmpdir.join("src.bin");
    if let Err(note) = download_to(bot, file_id, &raw_path, state.config.max_file_bytes).await {
        bot.send_message(chat, format!("다운로드 실패: {note}"))
            .await
            .ok();
        return None;
    }
    // 움직임 판정까지 끝난 실제 형식을 돌려준다.
    let outcome = match convert_file(
        &raw_path,
        &tmpdir.join("sticker"),
        fmt,
        opts,
        state.config.tgs_fps,
        state.config.convert_timeout_secs,
        tmpdir,
    )
    .await
    {
        Ok(o) => o,
        Err(e) => {
            tracing::info!("재변환 실패 fmt={} opts={opts:?} err={e}", fmt.as_str());
            bot.send_message(chat, format!("재변환에 실패했습니다: {e}"))
                .await
                .ok();
            return None;
        }
    };
    let _ = set_name;
    let (out_path, actual) = (outcome.path, outcome.fmt);
    // 기존 결과 메시지의 파일만 교체한다. 실패하면 새 메시지로 폴백.
    if let Some(rid) = replace_id {
        let mut doc = InputMediaDocument::new(InputFile::file(&out_path));
        doc.disable_content_type_detection = Some(true);
        let media = InputMedia::Document(doc);
        if bot.edit_message_media(chat, rid, media).await.is_ok() {
            return Some((rid, actual));
        }
    }
    match send_result(bot, chat, &out_path, actual).await {
        Ok(id) => Some((id, actual)),
        Err(_) => {
            bot.send_message(chat, "전송에 실패했습니다. 잠시 후 다시 시도해 주세요.")
                .await
                .ok();
            None
        }
    }
}

pub async fn on_message(bot: Bot, msg: Message, state: Arc<AppState>) -> Result<(), RequestError> {
    let Some(user) = msg.from.as_ref().cloned() else {
        return Ok(());
    };
    if !state.allowed(&user) {
        if msg.text().is_some_and(|t| t.starts_with("/start")) {
            // ID는 로그에만 남겨 본인이 확인할 수 있게 한다. 응답은 하지 않는다.
            tracing::info!(
                "/start from unauthorized user id={} username={:?}",
                user.id.0,
                user.username
            );
        }
        return Ok(());
    }
    let chat = msg.chat.id;

    if let Some(text) = msg.text() {
        let cmd = text.split_whitespace().next().unwrap_or("");
        if cmd == "/start" || cmd.starts_with("/start@") {
            bot.send_message(chat, USAGE).await?;
            return Ok(());
        }
        if cmd == "/help" || cmd.starts_with("/help@") {
            bot.send_message(chat, USAGE).await?;
            return Ok(());
        }
        if cmd == "/create" || cmd.starts_with("/create@") {
            let arg = text[cmd.len()..].trim_start();
            match parse_create_input(arg) {
                Ok(source) => {
                    start_create(&bot, &state, chat, user.id, msg.id, source).await;
                }
                Err(CreateRefusal::Arca) => {
                    bot.send_message(chat, CreateRefusal::Arca.to_string())
                        .await?;
                }
                Err(CreateRefusal::Invalid(msg)) => {
                    bot.send_message(chat, msg).await?;
                }
            }
            return Ok(());
        }
        if let Some(name) = parse_pack_input(text) {
            show_pack_options(&bot, &state, chat, user.id, Some(msg.id), name).await;
            return Ok(());
        }
        return Ok(());
    }

    if let Some(st) = msg.sticker() {
        let spec = spec_of(st);
        // 결과 전송까지 성공한 뒤에만 원본 스티커 메시지를 지운다.
        let ok = convert_and_reply(
            &bot,
            &state,
            chat,
            msg.id,
            user.id,
            &spec,
            st.set_name.as_deref(),
        )
        .await;
        if ok {
            spawn_delete(&bot, chat, msg.id);
        }
        return Ok(());
    }

    if let Some(doc) = msg.document() {
        let name = doc.file_name.clone().unwrap_or_default().to_lowercase();
        if !(name.ends_with(".webp") || name.ends_with(".webm") || name.ends_with(".tgs")) {
            return Ok(()); // 스티커 파일이 아니면 무시
        }
        let spec = StickerSpec {
            file_id: doc.file.id.clone(),
            emoji: String::new(),
            is_animated: false,
            is_video: false,
            premium_file_id: None,
        };
        convert_and_reply(&bot, &state, chat, msg.id, user.id, &spec, None).await;
        return Ok(());
    }

    // 커스텀 이모지
    let mut ids: Vec<teloxide::types::CustomEmojiId> = vec![];
    let all: Vec<&MessageEntity> = msg
        .entities()
        .into_iter()
        .flatten()
        .chain(msg.caption_entities().into_iter().flatten())
        .collect();
    for ent in all {
        if let MessageEntityKind::CustomEmoji { custom_emoji_id } = &ent.kind {
            if !ids.contains(custom_emoji_id) {
                ids.push(custom_emoji_id.clone());
            }
        }
    }
    if ids.is_empty() {
        return Ok(());
    }
    ids.truncate(10);
    let stickers = match with_retry("getCustomEmojiStickers", || async {
        bot.get_custom_emoji_stickers(ids.clone()).await
    })
    .await
    {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("getCustomEmojiStickers 실패: {e}");
            bot.send_message(chat, "커스텀 이모지를 가져오지 못했습니다.")
                .await?;
            return Ok(());
        }
    };
    for st in &stickers {
        let spec = spec_of(st);
        convert_and_reply(&bot, &state, chat, msg.id, user.id, &spec, None).await;
    }
    Ok(())
}

/// 팩 링크/이름을 받으면 바로 시작하지 않고 옵션 화면을 먼저 보여준다.
/// 팩 정보를 미리 가져와 제목·개수를 표시한다.
async fn show_pack_options(
    bot: &Bot,
    state: &Arc<AppState>,
    chat: ChatId,
    user_id: UserId,
    link_msg_id: Option<MessageId>,
    set_name: String,
) {
    let set = match with_retry("getStickerSet", || async {
        bot.get_sticker_set(set_name.clone()).await
    })
    .await
    {
        Ok(s) => s,
        Err(e) => {
            tracing::info!("옵션 화면용 getStickerSet 실패 set={set_name} err={e}");
            bot.send_message(
                chat,
                format!("팩을 가져오지 못했습니다: {set_name}\n이름을 확인해 주세요."),
            )
            .await
            .ok();
            return;
        }
    };
    if set.stickers.is_empty() {
        bot.send_message(chat, "빈 팩입니다.").await.ok();
        return;
    }
    let opts = ConvertOptions::default();
    let mut store = state.pack_opt_store.lock().await;
    let token = store.insert(PackOptEntry {
        owner: user_id.0,
        pack_name: set_name.clone(),
        opts,
        started: false,
        link_msg_id: link_msg_id.map(|m| m.0),
        created: std::time::Instant::now(),
    });
    drop(store);
    let kb = pack_option_keyboard(&opts, &token);
    bot.send_message(
        chat,
        format!(
            "팩: {}\n{}개 스티커\n옵션을 고르고 시작하기를 눌러주세요.",
            set.title,
            set.stickers.len()
        ),
    )
    .reply_markup(kb)
    .await
    .ok();
}

/// 옵션 화면에서 고른 설정으로 팩 작업을 시작한다. 동시 실행은 시작 시점에 막는다.
async fn start_pack_job(
    bot: &Bot,
    state: &Arc<AppState>,
    chat: ChatId,
    user_id: UserId,
    set_name: String,
    opts: ConvertOptions,
    link_msg_id: Option<MessageId>,
) {
    let _start_guard = state.start_lock.lock().await;
    {
        let jobs = state.jobs.lock().await;
        if let Some(h) = jobs.get(&user_id.0) {
            if !h.task.is_finished() {
                bot.send_message(
                    chat,
                    "이미 팩 변환이 진행 중입니다. 끝난 뒤 다시 요청해 주세요.",
                )
                .await
                .ok();
                return;
            }
        }
    }
    let cancel_kb = InlineKeyboardMarkup::new([[InlineKeyboardButton::callback("취소", "cancel")]]);
    let status = match bot
        .send_message(chat, format!("팩 준비 중: {set_name}"))
        .reply_markup(cancel_kb.clone())
        .await
    {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("status 메시지 전송 실패: {e}");
            return;
        }
    };
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let bot2 = bot.clone();
    let state2 = state.clone();
    let task = tokio::spawn(async move {
        let mut limits = state2.limits();
        limits.convert_opts = opts;
        let bot3 = bot2.clone();
        let ok = run_pack_job(
            bot2,
            limits,
            set_name.clone(),
            chat,
            status.id,
            cancel_rx,
            cancel_kb,
        )
        .await;
        state2.jobs.lock().await.remove(&user_id.0);
        // ZIP 전송까지 성공한 뒤에만 링크 메시지를 지운다.
        if ok {
            if let Some(mid) = link_msg_id {
                spawn_delete(&bot3, chat, mid);
            }
        }
    });
    state
        .jobs
        .lock()
        .await
        .insert(user_id.0, JobHandle { task, cancel_tx });
}

/// `/create`: 같은 사용자는 한 번에 1개 작업만(팩 변환과 공유).
async fn start_create(
    bot: &Bot,
    state: &Arc<AppState>,
    chat: ChatId,
    user_id: UserId,
    cmd_msg_id: MessageId,
    source: crate::create::Source,
) {
    let _start_guard = state.start_lock.lock().await;
    {
        let jobs = state.jobs.lock().await;
        if let Some(h) = jobs.get(&user_id.0) {
            if !h.task.is_finished() {
                bot.send_message(
                    chat,
                    "이미 작업이 진행 중입니다. 끝난 뒤 다시 요청해 주세요.",
                )
                .await
                .ok();
                return;
            }
        }
    }
    let cancel_kb = InlineKeyboardMarkup::new([[InlineKeyboardButton::callback("취소", "cancel")]]);
    let status = match bot
        .send_message(chat, "준비 중…")
        .reply_markup(cancel_kb.clone())
        .await
    {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("status 메시지 전송 실패: {e}");
            return;
        }
    };
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let bot2 = bot.clone();
    let state2 = state.clone();
    let req = CreateRequest {
        user_id,
        source,
        bot_username: state.bot_username.clone(),
    };
    let task = tokio::spawn(async move {
        let bot3 = bot2.clone();
        let ok = run_create_job(
            bot2,
            state2.limits(),
            req,
            chat,
            status.id,
            cancel_rx,
            cancel_kb,
        )
        .await;
        state2.jobs.lock().await.remove(&user_id.0);
        // 팩 링크 전송까지 성공한 뒤에만 명령 메시지를 지운다.
        if ok {
            spawn_delete(&bot3, chat, cmd_msg_id);
        }
    });
    state
        .jobs
        .lock()
        .await
        .insert(user_id.0, JobHandle { task, cancel_tx });
}

pub async fn on_callback(
    bot: Bot,
    q: CallbackQuery,
    state: Arc<AppState>,
) -> Result<(), RequestError> {
    // 버튼을 누르면 반드시 응답한다. 안 하면 클라이언트에서 로딩이 계속 돈다.
    let data = q.data.clone().unwrap_or_default();
    tracing::info!("callback from user id={} data={data:?}", q.from.id.0);
    if !state.allowed(&q.from) {
        bot.answer_callback_query(q.id).await?;
        return Ok(());
    }
    if let Some(name) = data.strip_prefix("p:") {
        bot.answer_callback_query(q.id).await?;
        if !crate::pack::is_valid_pack_name(name) {
            return Ok(());
        }
        let Some(maybe_msg) = q.message else {
            return Ok(());
        };
        let chat = match &maybe_msg {
            teloxide::types::MaybeInaccessibleMessage::Regular(m) => m.chat.id,
            teloxide::types::MaybeInaccessibleMessage::Inaccessible(m) => m.chat.id,
        };
        // 팩 버튼 경유: 지울 사용자 메시지가 없으므로 링크 ID 없이 진행한다.
        show_pack_options(&bot, &state, chat, q.from.id, None, name.to_string()).await;
    } else if let Some(rest) = data.strip_prefix("popt:") {
        handle_pack_opt(&bot, &state, q, rest).await?;
    } else if let Some(token) = data.strip_prefix("pgo:") {
        handle_pack_go(&bot, &state, q, token).await?;
    } else if let Some(rest) = data.strip_prefix("opt:") {
        handle_opt(&bot, &state, q, rest).await?;
    } else if data == "cancel" {
        let jobs = state.jobs.lock().await;
        match jobs.get(&q.from.id.0) {
            Some(h) if !h.task.is_finished() => {
                h.cancel_tx.send(true).ok();
                bot.answer_callback_query(q.id).text("취소 중…").await?;
            }
            _ => {
                bot.answer_callback_query(q.id)
                    .text("진행 중인 작업이 없습니다.")
                    .await?;
            }
        }
    } else {
        bot.answer_callback_query(q.id).await?;
    }
    Ok(())
}

/// 옵션 버튼 처리. 같은 토큰 연타는 진행 중이면 무시하고 알린다.
async fn handle_opt(
    bot: &Bot,
    state: &Arc<AppState>,
    q: CallbackQuery,
    rest: &str,
) -> Result<(), RequestError> {
    let Some((token, field, value)) = parse_opt_data(rest) else {
        bot.answer_callback_query(q.id)
            .text("버튼 형식이 이상합니다.")
            .await?;
        return Ok(());
    };
    let Some(maybe_msg) = q.message else {
        bot.answer_callback_query(q.id)
            .text("메시지를 찾을 수 없습니다.")
            .await?;
        return Ok(());
    };
    let (chat, opt_msg_id) = pack_opt_message_ids(&maybe_msg);
    // 잠금 안에서 확인→적용→busy 설정을 한 번에 한다.
    let job = {
        let mut store = state.opt_store.lock().await;
        let Some(e) = store.get_mut(&token) else {
            bot.answer_callback_query(q.id)
                .text("만료됐으니 스티커를 다시 보내주세요.")
                .await?;
            return Ok(());
        };
        if e.owner != q.from.id.0 {
            bot.answer_callback_query(q.id)
                .text("요청한 분만 누를 수 있습니다.")
                .await?;
            return Ok(());
        }
        if e.busy {
            bot.answer_callback_query(q.id)
                .text("변환 중입니다. 끝난 뒤 다시 눌러주세요.")
                .show_alert(true)
                .await?;
            return Ok(());
        }
        let mut opts = e.opts;
        if !apply_opt_value(&mut opts, field, &value) {
            bot.answer_callback_query(q.id)
                .text("알 수 없는 옵션입니다.")
                .await?;
            return Ok(());
        }
        if opts == e.opts {
            bot.answer_callback_query(q.id)
                .text("이미 선택돼 있습니다.")
                .await?;
            return Ok(());
        }
        e.busy = true;
        {
            let ans_bot = bot.clone();
            let qid = q.id.clone();
            tokio::spawn(async move {
                ans_bot.answer_callback_query(qid).await.ok();
            });
        }
        (
            e.file_id.clone(),
            e.fmt,
            e.set_name.clone(),
            opts,
            token.to_string(),
            e.result_msg_id,
        )
    };
    let (file_id, fmt, set_name, opts, token, old_result_id) = job;
    // 버튼은 체크 표시만 옮기고, 첨부파일 캡션을 작업 중으로 바꾼다. 전부 뒤에서 병렬로.
    {
        let edit_bot = bot.clone();
        let kb = option_keyboard(
            fmt,
            &opts,
            &token,
            set_name.as_deref().and_then(pack_button_data).as_deref(),
        );
        tokio::spawn(async move {
            edit_bot
                .edit_message_reply_markup(chat, opt_msg_id)
                .reply_markup(kb)
                .await
                .ok();
        });
    }
    if let Some(id) = old_result_id {
        let cap_bot = bot.clone();
        tokio::spawn(async move {
            cap_bot
                .edit_message_caption(chat, MessageId(id))
                .caption("작업 중…")
                .await
                .ok();
        });
    }
    let working = old_result_id.map(MessageId);
    let bot2 = bot.clone();
    let state2 = state.clone();
    let set_name2 = set_name.clone();
    tokio::spawn(async move {
        let new_id = reconvert_and_send(
            &bot2,
            &state2,
            chat,
            &token,
            &file_id,
            fmt,
            set_name.as_deref(),
            &opts,
            working,
        )
        .await;
        let mut store = state2.opt_store.lock().await;
        if let Some(e) = store.get_mut(&token) {
            if let Some((nid, actual)) = new_id {
                e.opts = opts;
                e.result_msg_id = Some(nid.0);
                // 움직임 판정으로 형식이 바뀌면(영상→정적) 옵션 행도 맞춘다.
                // 정적으로 판정된 스티커는 해상도 행만 뜬다.
                if e.fmt != actual {
                    e.fmt = actual;
                    let kb = option_keyboard(
                        actual,
                        &opts,
                        &token,
                        set_name2.as_deref().and_then(pack_button_data).as_deref(),
                    );
                    let bot3 = bot2.clone();
                    tokio::spawn(async move {
                        bot3.edit_message_reply_markup(chat, opt_msg_id)
                            .reply_markup(kb)
                            .await
                            .ok();
                    });
                }
            } else {
                e.result_msg_id = None;
            }
            e.busy = false;
        }
    });
    Ok(())
}

fn pack_opt_message_ids(
    maybe_msg: &teloxide::types::MaybeInaccessibleMessage,
) -> (ChatId, MessageId) {
    match maybe_msg {
        teloxide::types::MaybeInaccessibleMessage::Regular(m) => (m.chat.id, m.id),
        teloxide::types::MaybeInaccessibleMessage::Inaccessible(m) => (m.chat.id, m.message_id),
    }
}

/// 팩 옵션 버튼 처리. 선택만 바꾸고 변환은 시작하지 않는다.
/// 같은 메시지의 ✓ 표시를 그 자리에서 갱신한다(버튼 누를 때만 1회 편집).
async fn handle_pack_opt(
    bot: &Bot,
    state: &Arc<AppState>,
    q: CallbackQuery,
    rest: &str,
) -> Result<(), RequestError> {
    let Some((token, field, value)) = parse_pack_opt_data(rest) else {
        bot.answer_callback_query(q.id)
            .text("버튼 형식이 이상합니다.")
            .await?;
        return Ok(());
    };
    let Some(maybe_msg) = q.message else {
        bot.answer_callback_query(q.id)
            .text("메시지를 찾을 수 없습니다.")
            .await?;
        return Ok(());
    };
    let (chat, msg_id) = pack_opt_message_ids(&maybe_msg);
    let kb = {
        let mut store = state.pack_opt_store.lock().await;
        let Some(e) = store.get_mut(&token) else {
            bot.answer_callback_query(q.id)
                .text("만료됐으니 스티커를 다시 보내주세요.")
                .await?;
            return Ok(());
        };
        if e.owner != q.from.id.0 {
            bot.answer_callback_query(q.id)
                .text("요청한 분만 누를 수 있습니다.")
                .await?;
            return Ok(());
        };
        if e.started {
            bot.answer_callback_query(q.id)
                .text("이미 시작했습니다.")
                .await?;
            return Ok(());
        }
        let mut opts = e.opts;
        if !apply_opt_value(&mut opts, field, &value) {
            bot.answer_callback_query(q.id)
                .text("알 수 없는 옵션입니다.")
                .await?;
            return Ok(());
        }
        if opts == e.opts {
            bot.answer_callback_query(q.id)
                .text("이미 선택돼 있습니다.")
                .await?;
            return Ok(());
        }
        e.opts = opts;
        bot.answer_callback_query(q.id).await?;
        pack_option_keyboard(&opts, &token)
    };
    bot.edit_message_reply_markup(chat, msg_id)
        .reply_markup(kb)
        .await
        .ok();
    Ok(())
}

/// 팩 `시작하기` 처리. 중복 시작은 막고(try_start), 동시 실행은 시작 시점에 막는다.
async fn handle_pack_go(
    bot: &Bot,
    state: &Arc<AppState>,
    q: CallbackQuery,
    token: &str,
) -> Result<(), RequestError> {
    let Some(maybe_msg) = q.message else {
        bot.answer_callback_query(q.id)
            .text("메시지를 찾을 수 없습니다.")
            .await?;
        return Ok(());
    };
    let (chat, msg_id) = pack_opt_message_ids(&maybe_msg);
    let job = {
        let mut store = state.pack_opt_store.lock().await;
        let Some(e) = store.get_mut(token) else {
            bot.answer_callback_query(q.id)
                .text("만료됐으니 스티커를 다시 보내주세요.")
                .await?;
            return Ok(());
        };
        if e.owner != q.from.id.0 {
            bot.answer_callback_query(q.id)
                .text("요청한 분만 누를 수 있습니다.")
                .await?;
            return Ok(());
        };
        // 동시 실행은 시작 시점에 막는다. 이미 돌고 있으면 started 표시 없이 돌려보낸다.
        {
            let jobs = state.jobs.lock().await;
            if let Some(h) = jobs.get(&q.from.id.0) {
                if !h.task.is_finished() {
                    bot.answer_callback_query(q.id)
                        .text("이미 팩 변환이 진행 중입니다.")
                        .await?;
                    return Ok(());
                }
            }
        }
        if !e.try_start() {
            bot.answer_callback_query(q.id)
                .text("이미 시작했습니다.")
                .await?;
            return Ok(());
        }
        bot.answer_callback_query(q.id).await?;
        (e.pack_name.clone(), e.opts, e.link_msg_id.map(MessageId))
    };
    // 옵션 메시지는 버튼을 떼고 시작됨으로 바꾼다. 중복 시작 경로를 없앤다.
    bot.delete_message(chat, msg_id).await.ok();
    bot.send_message(chat, "시작했습니다. 진행 상황은 아래 메시지에 표시됩니다.")
        .await
        .ok();
    let (pack_name, opts, link_msg_id) = job;
    start_pack_job(bot, state, chat, q.from.id, pack_name, opts, link_msg_id).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_mentions_pack_link() {
        assert!(USAGE.contains("addstickers"));
    }

    #[test]
    fn usage_mentions_create() {
        assert!(USAGE.contains("/create"));
        assert!(USAGE.contains("아카콘"));
    }

    #[test]
    fn empty_allowlist_allows_nobody() {
        let state = AppState::new(Config {
            bot_token: "x".into(),
            allowed_user_ids: Default::default(),
            tgs_fps: 30,
            convert_timeout_secs: 60,
            download_concurrency: 4,
            convert_concurrency: 2,
            zip_split_bytes: 1,
            max_file_bytes: 1,
            allow_delete_webhook: false,
        });
        let user = teloxide::types::User {
            id: UserId(1),
            is_bot: false,
            first_name: "a".into(),
            last_name: None,
            username: None,
            language_code: None,
            is_premium: false,
            added_to_attachment_menu: false,
        };
        assert!(!state.allowed(&user));
    }
}
