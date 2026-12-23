//! 팩 전체 변환: 다운로드 → 변환 → ZIP 분할 전송. 진행률/취소/실패 격리.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// `with_retry_notify`의 중단 사유. 취소는 flood sleep 중에도 즉시 빠져나온다.
#[derive(Debug)]
pub enum RetryError {
    Cancelled,
    Failed(RequestError),
}

impl std::fmt::Display for RetryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(f, "취소됨"),
            Self::Failed(e) => write!(f, "{e}"),
        }
    }
}

impl From<RequestError> for RetryError {
    fn from(e: RequestError) -> Self {
        Self::Failed(e)
    }
}

use teloxide::net::Download;
use teloxide::prelude::*;
use teloxide::types::{ChatId, InlineKeyboardMarkup, InputFile, MessageId};
use teloxide::{ApiError, RequestError};
use tokio::sync::{watch, Semaphore};

use crate::convert::{convert_file, detect_format, ConvertOptions, StickerFormat};

pub const PROGRESS_MIN_INTERVAL: Duration = Duration::from_secs(2);

/// 팩 이름 검증: 영문자, 숫자, 밑줄, 1~64자.
pub fn is_valid_pack_name(name: &str) -> bool {
    let len = name.len();
    (1..=64).contains(&len) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// 팩 링크 3종/팩 이름에서 팩 이름을 뽑는다. 유효하지 않으면 None.
pub fn parse_pack_input(text: &str) -> Option<String> {
    let t = text.trim();
    if t.is_empty() || t.len() > 256 || t.contains('\n') {
        return None;
    }
    let low = t.to_lowercase();
    let name = if low.starts_with("https://t.me/addstickers/")
        || low.starts_with("http://t.me/addstickers/")
    {
        t.rsplit('/').next().unwrap_or("").trim()
    } else if low.starts_with("tg://addstickers") {
        // tg://addstickers?set=<이름>
        let q = t.split_once('?').map(|x| x.1).unwrap_or("");
        let mut found = None;
        for pair in q.split('&') {
            if let Some(v) = pair.strip_prefix("set=") {
                found = Some(v.trim());
                break;
            }
        }
        found.unwrap_or("")
    } else if t.contains("://") || t.contains('/') || t.contains(' ') {
        return None;
    } else {
        t
    };
    let name = name.trim().trim_end_matches('/');
    if is_valid_pack_name(name) {
        Some(name.to_string())
    } else {
        None
    }
}

/// 인라인 버튼 callback_data(64바이트 제한). `p:<이름>`이 64바이트 이내일 때만
/// 팩 이름을 직접 넣어 버튼이 재시작 후에도 살아남게 한다. 넘으면 None →
/// 호출자가 팩 링크 전송을 안내한다.
pub fn pack_button_data(set_name: &str) -> Option<String> {
    let data = format!("p:{set_name}");
    if data.len() <= 64 {
        Some(data)
    } else {
        None
    }
}

#[derive(Debug, Clone)]
pub struct PackItemResult {
    pub index: usize, // 1-based
    pub emoji: String,
    pub src_format: String,
    pub ok: bool,
    pub out_name: String, // zip 내부 파일명 (실패 시 원본 복사본)
    pub note: String,
}

pub fn build_manifest(set_name: &str, title: &str, items: &[PackItemResult]) -> String {
    let ok = items.iter().filter(|i| i.ok).count();
    let mut out = format!(
        "팩 이름: {set_name}\n팩 제목: {title}\n총 개수: {}\n성공: {ok}\n실패: {}\n\n번호 | 이모지 | 원본 | 결과\n",
        items.len(),
        items.len() - ok
    );
    for it in items {
        let status = if it.ok {
            "성공".to_string()
        } else {
            format!("실패({})", it.note)
        };
        let emoji = if it.emoji.is_empty() { "-" } else { &it.emoji };
        out.push_str(&format!(
            "{:03} | {} | {} | {} | {}\n",
            it.index, emoji, it.src_format, it.out_name, status
        ));
    }
    out
}

/// 누적 크기로 ZIP 그룹을 나눈다. 거대한 ZIP을 만든 뒤 쪼개지 않는다.
/// 반환: (시작 인덱스, 끝 인덱스) 범위 목록.
pub fn plan_groups(sizes: &[u64], split_bytes: u64) -> Vec<(usize, usize)> {
    let mut groups = vec![];
    let mut start = 0usize;
    let mut acc = 0u64;
    for (i, &s) in sizes.iter().enumerate() {
        if i > start && acc + s > split_bytes {
            groups.push((start, i));
            start = i;
            acc = 0;
        }
        acc += s;
    }
    if start < sizes.len() || sizes.is_empty() {
        groups.push((start, sizes.len()));
    }
    groups
}

/// 번호 순서대로 ZIP(들)을 쓴다. manifest는 마지막 ZIP에 포함한다.
pub fn write_zips(
    files: &[(String, PathBuf)],
    manifest: &str,
    out_dir: &Path,
    stem: &str,
    split_bytes: u64,
) -> std::io::Result<Vec<PathBuf>> {
    use std::io::Write;
    let sizes: Vec<u64> = files
        .iter()
        .map(|(_, p)| p.metadata().map(|m| m.len()).unwrap_or(0))
        .collect();
    let groups = plan_groups(&sizes, split_bytes);
    let multi = groups.len() > 1;
    let mut paths = vec![];
    for (gi, (s, e)) in groups.iter().enumerate() {
        let name = if multi {
            format!("{stem}_part{}.zip", gi + 1)
        } else {
            format!("{stem}.zip")
        };
        let zp = out_dir.join(name);
        let f = std::fs::File::create(&zp)?;
        let mut zw = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (arcname, path) in &files[*s..*e] {
            zw.start_file(arcname, opts)?;
            let mut src = std::fs::File::open(path)?;
            std::io::copy(&mut src, &mut zw)?;
        }
        if gi + 1 == groups.len() {
            zw.start_file("manifest.txt", opts)?;
            zw.write_all(manifest.as_bytes())?;
        }
        zw.finish()?;
        paths.push(zp);
    }
    Ok(paths)
}

#[derive(Clone)]
pub struct PackLimits {
    pub tgs_fps: u32,
    pub convert_timeout_secs: u64,
    pub max_file_bytes: u64,
    pub split_bytes: u64,
    pub dl_sem: Arc<Semaphore>,
    pub cv_sem: Arc<Semaphore>,
    /// 429 대기 알림 수신처. 값은 가장 늦은 해제 시각(deadline)이다.
    /// 병렬 호출이 동시에 429를 맞아도 max 집계라 서로 지우지 않는다.
    /// `None`이면 알림 없이 기존 동작 그대로다.
    pub flood_tx: Option<watch::Sender<Option<Instant>>>,
    /// 팩 내 항목 변환 옵션. 정적 항목은 해상도만, 영상/TGS는 프레임·색까지 쓴다.
    pub convert_opts: ConvertOptions,
}

/// 429 retry_after 존중 + 네트워크 오류 제한 재시도.
pub async fn with_retry<T, F, Fut>(what: &str, op: F) -> Result<T, RequestError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, RequestError>> + Send,
{
    with_retry_notify(what, op, None, None)
        .await
        .map_err(|e| match e {
            RetryError::Failed(e) => e,
            // 취소 경로가 없으면 Cancelled는 올 수 없다.
            RetryError::Cancelled => unreachable!("취소 없는 with_retry에서 취소 발생"),
        })
}

/// `with_retry`에 429 대기 알림과 취소 감지를 붙인 변형.
///
/// - flood: 429를 받으면 해제 시각(deadline)을 max 집계로 알리고,
///   재시도 시작(대기 종료) 시점이 지나면 해제한다. 여러 호출이 겹쳐도
///   한쪽 해제가 다른 쪽 대기를 지우지 않는다. 네트워크 오류 재시도는
///   짧아서 알리지 않는다. `None`이면 기존 동작 그대로다.
/// - cancel: 대기 sleep 중 취소되면 즉시 `Cancelled`로 빠져나온다.
///   `None`이면 취소 없이 기존 동작 그대로다.
pub async fn with_retry_notify<T, F, Fut>(
    what: &str,
    mut op: F,
    flood: Option<&watch::Sender<Option<Instant>>>,
    cancel: Option<watch::Receiver<bool>>,
) -> Result<T, RetryError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, RequestError>> + Send,
{
    let mut cancel = cancel;
    let mut delay = Duration::from_secs(1);
    for attempt in 0..4 {
        match op().await {
            Ok(v) => return Ok(v),
            Err(RequestError::RetryAfter(s)) => {
                let wait = Duration::from_secs(s.seconds() as u64 + 1);
                tracing::warn!("{what}: 429 수신, {wait:?} 후 재시도");
                // 해제 시각을 max 집계로 알린다. 병렬 호출이 겹쳐도
                // 한쪽 해제가 다른 쪽 대기를 지우지 않는다.
                if let Some(tx) = flood {
                    let deadline = Instant::now() + wait;
                    tx.send_modify(|cur| {
                        let keep = cur.map_or(deadline, |d| d.max(deadline));
                        *cur = Some(keep);
                    });
                }
                // 취소되면 긴 retry_after를 끝까지 자지 않고 즉시 빠져나온다.
                match cancel.as_mut() {
                    Some(rx) => tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = rx.changed() => return Err(RetryError::Cancelled),
                    },
                    None => tokio::time::sleep(wait).await,
                }
                // 대기 종료 시점이 지났으면 해제한다. 아직 다른 호출의
                // deadline이 남아 있으면 건드리지 않는다.
                if let Some(tx) = flood {
                    tx.send_modify(|cur| {
                        if cur.is_some_and(|d| d <= Instant::now()) {
                            *cur = None;
                        }
                    });
                }
            }
            Err(e) if is_network(&e) && attempt < 3 => {
                tracing::warn!("{what}: 네트워크 오류({e}), {delay:?} 후 재시도");
                match cancel.as_mut() {
                    Some(rx) => tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = rx.changed() => return Err(RetryError::Cancelled),
                    },
                    None => tokio::time::sleep(delay).await,
                }
                delay *= 2;
            }
            Err(e) => return Err(RetryError::Failed(e)),
        }
    }
    unreachable!()
}

fn is_network(e: &RequestError) -> bool {
    matches!(e, RequestError::Network(_) | RequestError::Io(_))
}

fn cancelled(rx: &watch::Receiver<bool>) -> bool {
    *rx.borrow()
}

struct Progress {
    last: Instant,
    force: bool,
}

async fn edit_progress(
    bot: &Bot,
    chat_id: ChatId,
    msg_id: MessageId,
    text: &str,
    p: &mut Progress,
    markup: Option<InlineKeyboardMarkup>,
) {
    if !p.force && p.last.elapsed() < PROGRESS_MIN_INTERVAL {
        return;
    }
    p.last = Instant::now();
    p.force = false;
    let mut req = bot.edit_message_text(chat_id, msg_id, text);
    if let Some(m) = markup {
        req = req.reply_markup(m);
    }
    match req.await {
        Ok(_) => {}
        // 내용이 같으면 에러가 난다. 무시한다.
        Err(RequestError::Api(ApiError::MessageNotModified)) => {}
        Err(RequestError::Api(ApiError::MessageIdInvalid)) => {}
        Err(e) => tracing::debug!("진행률 갱신 실패(무시): {e}"),
    }
}

pub struct StickerSpec {
    pub file_id: teloxide::types::FileId,
    pub emoji: String,
    pub is_animated: bool,
    pub is_video: bool,
    pub premium_file_id: Option<teloxide::types::FileId>,
}

pub fn spec_of(st: &teloxide::types::Sticker) -> StickerSpec {
    let premium_file_id = match &st.kind {
        teloxide::types::StickerKind::Regular { premium_animation } => {
            premium_animation.as_ref().map(|f| f.id.clone())
        }
        _ => None,
    };
    StickerSpec {
        file_id: st.file.id.clone(),
        emoji: st.emoji.clone().unwrap_or_default(),
        is_animated: st.is_animated(),
        is_video: st.is_video(),
        premium_file_id,
    }
}

pub async fn download_to(
    bot: &Bot,
    file_id: &teloxide::types::FileId,
    dest: &Path,
    max_bytes: u64,
) -> Result<(), String> {
    // 동시 다운로드 시 빈 파일이 떨어지는 경우가 있어 전체를 재시도한다.
    // getFile을 매번 새로 불러 file_path를 갱신하고, 받은 크기가 선언 크기와
    // 다르면 실패로 본다.
    let mut last_err = String::new();
    for attempt in 1..=4 {
        match download_once(bot, file_id, dest, max_bytes).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                tracing::warn!("다운로드 재시도 {attempt}/4: {e}");
                last_err = e;
                tokio::fs::remove_file(dest).await.ok();
                tokio::time::sleep(Duration::from_millis(300 * attempt)).await;
            }
        }
    }
    Err(last_err)
}

async fn download_once(
    bot: &Bot,
    file_id: &teloxide::types::FileId,
    dest: &Path,
    max_bytes: u64,
) -> Result<(), String> {
    let file = with_retry("getFile", || async { bot.get_file(file_id.clone()).await })
        .await
        .map_err(|e| format!("getFile 실패: {e}"))?;
    if file.size as u64 > max_bytes {
        return Err(format!("파일이 너무 큼 ({}B)", file.size));
    }
    if file.path.is_empty() {
        return Err("파일 경로 없음".to_string());
    }
    let mut out = tokio::fs::File::create(dest)
        .await
        .map_err(|e| e.to_string())?;
    bot.download_file(&file.path, &mut out)
        .await
        .map_err(|e| format!("다운로드 실패: {e}"))?;
    // tokio::fs::File은 drop만으로 쓰기 완료가 보장되지 않는다.
    // flush 없이 크기를 재면 부분/빈 파일로 보이는 레이스가 난다.
    tokio::io::AsyncWriteExt::flush(&mut out)
        .await
        .map_err(|e| e.to_string())?;
    drop(out);
    let size = tokio::fs::metadata(dest)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    if size == 0 {
        return Err("빈 파일".to_string());
    }
    if file.size > 0 && size != file.size as u64 {
        return Err(format!("크기 불일치 (선언 {}B, 받음 {size}B)", file.size));
    }
    if size > max_bytes {
        tokio::fs::remove_file(dest).await.ok();
        return Err(format!("파일이 너무 큼 ({size}B)"));
    }
    Ok(())
}

fn fallback_ext(is_animated: bool, is_video: bool) -> &'static str {
    if is_animated {
        "tgs"
    } else if is_video {
        "webm"
    } else {
        "webp"
    }
}

/// 팩 전체를 변환해 ZIP(들)으로 전송한다. 임시 디렉터리는 TempDir가 항상 정리한다.
#[allow(clippy::too_many_arguments)]
/// ZIP 전송 성공 판정. 항목 일부 실패(manifest)는 성공으로 본다.
/// ZIP이 하나라도 전송됐고 전송 실패가 없어야 true다.
fn pack_send_succeeded(zip_parts: usize, send_failed: usize) -> bool {
    zip_parts > 0 && send_failed == 0
}

pub async fn run_pack_job(
    bot: Bot,
    params: PackLimits,
    set_name: String,
    chat_id: ChatId,
    status_msg_id: MessageId,
    cancel_rx: watch::Receiver<bool>,
    cancel_markup: InlineKeyboardMarkup,
) -> bool {
    // TempDir가 Drop 될 때(성공·실패·취소·태스크 중단 모두) 정리한다.
    let _tmp = match tempfile::tempdir() {
        Ok(t) => t,
        Err(e) => {
            bot.edit_message_text(
                chat_id,
                status_msg_id,
                format!("임시 디렉터리를 만들 수 없습니다: {e}"),
            )
            .await
            .ok();
            return false;
        }
    };
    let tmpdir: PathBuf = _tmp.path().to_path_buf();
    let mut prog = Progress {
        last: Instant::now() - PROGRESS_MIN_INTERVAL,
        force: true,
    };

    let sticker_set = match with_retry("getStickerSet", || async {
        bot.get_sticker_set(set_name.clone()).await
    })
    .await
    {
        Ok(s) => s,
        Err(e) => {
            bot.edit_message_text(
                chat_id,
                status_msg_id,
                format!("팩을 가져오지 못했습니다: {set_name}\n이름을 확인해 주세요."),
            )
            .await
            .ok();
            tracing::info!("getStickerSet 실패 set={set_name} err={e}");
            return false;
        }
    };
    let total = sticker_set.stickers.len();
    if total == 0 {
        bot.edit_message_text(chat_id, status_msg_id, "빈 팩입니다.")
            .await
            .ok();
        return false;
    }
    let title = sticker_set.title.clone();
    edit_progress(
        &bot,
        chat_id,
        status_msg_id,
        &format!("변환 중 0/{total}"),
        &mut prog,
        Some(cancel_markup.clone()),
    )
    .await;

    let items: Vec<Option<PackItemResult>> = vec![None; total];
    let items = Arc::new(tokio::sync::Mutex::new(items));
    let done = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let mut handles = vec![];
    for (i, st) in sticker_set.stickers.iter().enumerate() {
        let spec = spec_of(st);
        let bot = bot.clone();
        let params = params.clone();
        let items = items.clone();
        let done = done.clone();
        let tmpdir = tmpdir.clone();
        let cancel_rx = cancel_rx.clone();
        handles.push(tokio::spawn(async move {
            let idx = i + 1;
            if cancelled(&cancel_rx) {
                items.lock().await[i] = Some(PackItemResult {
                    index: idx,
                    emoji: spec.emoji.clone(),
                    src_format: "cancelled".into(),
                    ok: false,
                    out_name: "(누락)".into(),
                    note: "취소됨".into(),
                });
                return;
            }
            let raw_path = tmpdir.join(format!("src_{idx:03}.bin"));
            let res = convert_one(&bot, &params, &spec, idx, &raw_path, &tmpdir).await;
            items.lock().await[i] = Some(res);
            done.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
    }
    // 진행률 갱신 루프: 완료 카운터를 폴링한다.
    let edit_bot = bot.clone();
    let edit_rx = cancel_rx.clone();
    let cancel_markup = cancel_markup.clone();
    let edit_markup = cancel_markup.clone();
    let edit_handle = tokio::spawn(async move {
        let mut p = Progress {
            last: Instant::now(),
            force: false,
        };
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let d = done_count(&done);
            if d >= total || cancelled(&edit_rx) {
                break;
            }
            edit_progress(
                &edit_bot,
                chat_id,
                status_msg_id,
                &format!("변환 중 {d}/{total}"),
                &mut p,
                Some(edit_markup.clone()),
            )
            .await;
        }
    });
    for h in handles {
        h.await.ok();
    }
    edit_handle.abort();

    if cancelled(&cancel_rx) {
        bot.edit_message_text(
            chat_id,
            status_msg_id,
            "취소했습니다. 임시 파일을 정리했습니다.",
        )
        .await
        .ok();
        return false;
    }

    let locked = items.lock().await;
    let results: Vec<PackItemResult> = locked.iter().filter_map(|x| x.clone()).collect();
    drop(locked);
    let manifest = build_manifest(&set_name, &title, &results);
    let mut files: Vec<(String, PathBuf)> = vec![];
    for it in &results {
        if it.out_name != "(누락)" {
            let p = tmpdir.join(&it.out_name);
            if p.exists() {
                files.push((it.out_name.clone(), p));
            }
        }
    }
    prog.force = true;
    edit_progress(
        &bot,
        chat_id,
        status_msg_id,
        &format!("변환 완료 {total}/{total} · ZIP 만드는 중…"),
        &mut prog,
        Some(cancel_markup.clone()),
    )
    .await;
    let split_bytes = params.split_bytes;
    let zip_paths = match tokio::task::spawn_blocking(move || {
        write_zips(&files, &manifest, &tmpdir, &set_name, split_bytes)
    })
    .await
    {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => {
            bot.edit_message_text(chat_id, status_msg_id, format!("ZIP 생성 실패: {e}"))
                .await
                .ok();
            return false;
        }
        Err(e) => {
            bot.edit_message_text(chat_id, status_msg_id, format!("ZIP 생성 실패: {e}"))
                .await
                .ok();
            return false;
        }
    };
    let failed = results.iter().filter(|r| !r.ok).count();
    let parts = zip_paths.len();
    let mut send_failed = 0usize;
    for (pi, zp) in zip_paths.iter().enumerate() {
        prog.force = true;
        edit_progress(
            &bot,
            chat_id,
            status_msg_id,
            &format!("ZIP 보내는 중 {}/{parts}…", pi + 1),
            &mut prog,
            Some(cancel_markup.clone()),
        )
        .await;
        let caption = if parts > 1 {
            format!("{title} ({}/{parts})", pi + 1)
        } else if failed > 0 {
            format!("{title} · 스티커 {total}개 중 {}개 성공", total - failed)
        } else {
            format!("{title} · 스티커 {total}개")
        };
        let name = zp.file_name().unwrap().to_string_lossy().to_string();
        let send = || async {
            let input = InputFile::file(zp);
            bot.send_document(chat_id, input)
                .caption(caption.clone())
                .await
        };
        if let Err(e) = with_retry(&format!("sendDocument {name}"), send).await {
            send_failed += 1;
            bot.send_message(chat_id, format!("ZIP 전송 실패({name}): {e}"))
                .await
                .ok();
        }
    }
    prog.force = true;
    let done_text = if failed > 0 {
        format!(
            "다 됐어요. {total}개 중 {}개 성공, {failed}개 실패했어요 (manifest 참조).",
            total - failed
        )
    } else {
        format!("다 됐어요. 스티커 {total}개 전부 변환했어요.")
    };
    edit_progress(&bot, chat_id, status_msg_id, &done_text, &mut prog, None).await;
    pack_send_succeeded(parts, send_failed)
}

fn done_count(done: &Arc<std::sync::atomic::AtomicUsize>) -> usize {
    done.load(std::sync::atomic::Ordering::SeqCst)
}

async fn convert_one(
    bot: &Bot,
    params: &PackLimits,
    spec: &StickerSpec,
    idx: usize,
    raw_path: &Path,
    tmpdir: &Path,
) -> PackItemResult {
    let fail = |note: String, src_fmt: &str| PackItemResult {
        index: idx,
        emoji: spec.emoji.clone(),
        src_format: src_fmt.to_string(),
        ok: false,
        out_name: "(누락)".into(),
        note: note.chars().take(100).collect(),
    };
    let _dl = params.dl_sem.clone().acquire_owned().await.unwrap();
    if let Err(note) = download_to(bot, &spec.file_id, raw_path, params.max_file_bytes).await {
        tracing::warn!("팩 항목 다운로드 실패 #{idx}: {note}");
        return fail(note, fallback_ext(spec.is_animated, spec.is_video));
    }
    drop(_dl);
    let head = tokio::fs::read(raw_path).await.unwrap_or_default();
    let head: &[u8] = &head[..head.len().min(128)];
    let fmt = match detect_format(head, spec.is_animated, spec.is_video) {
        Some(f) => f,
        None => {
            tracing::warn!(
                "팩 항목 형식 판정 실패 #{idx} animated={} video={} head={:02x?}",
                spec.is_animated,
                spec.is_video,
                &head[..head.len().min(16)]
            );
            return stash_original(raw_path, tmpdir, idx, spec, "알 수 없는 형식").await;
        }
    };
    let _cv = params.cv_sem.clone().acquire_owned().await.unwrap();
    // 움직임 판정과 GIF 변환을 한 번의 디코딩으로 끝낸다.
    // 정적이면 PNG가 나오고, out_name/src_format(manifest)도 실제 결과 기준이다.
    let stem = tmpdir.join(format!("{idx:03}"));
    let conv = convert_file(
        raw_path,
        &stem,
        fmt,
        &params.convert_opts,
        params.tgs_fps,
        params.convert_timeout_secs,
        tmpdir,
    )
    .await;
    drop(_cv);
    let outcome = match conv {
        Ok(o) => o,
        Err(e) => {
            // tgs 렌더 실패 등: 원본 그대로 ZIP에 넣는다.
            tracing::warn!("팩 항목 변환 실패 #{idx} fmt={} err={e}", fmt.as_str());
            return stash_original(raw_path, tmpdir, idx, spec, &e.to_string()).await;
        }
    };
    let out_name = format!("{idx:03}{}", outcome.fmt.target_ext());
    debug_assert_eq!(
        outcome.path.file_name().and_then(|n| n.to_str()),
        Some(out_name.as_str())
    );
    let mut res = PackItemResult {
        index: idx,
        emoji: spec.emoji.clone(),
        src_format: outcome.fmt.as_str().into(),
        ok: true,
        out_name,
        note: String::new(),
    };
    // 프리미엄 스티커 이펙트: 별도 TGS. 있으면 함께 변환한다.
    if let Some(prem_id) = &spec.premium_file_id {
        let prem_raw = tmpdir.join(format!("src_{idx:03}_premium.bin"));
        match download_to(bot, prem_id, &prem_raw, params.max_file_bytes).await {
            Ok(()) => {
                let _cv2 = params.cv_sem.clone().acquire_owned().await.unwrap();
                let r = convert_file(
                    &prem_raw,
                    &tmpdir.join(format!("{idx:03}_premium")),
                    StickerFormat::Tgs,
                    &params.convert_opts,
                    params.tgs_fps,
                    params.convert_timeout_secs,
                    tmpdir,
                )
                .await;
                drop(_cv2);
                tokio::fs::remove_file(&prem_raw).await.ok();
                if r.is_err() {
                    res.note = "이펙트 제외".into();
                }
            }
            Err(_) => res.note = "이펙트 제외".into(),
        }
    }
    tokio::fs::remove_file(raw_path).await.ok();
    res
}

async fn stash_original(
    raw_path: &Path,
    tmpdir: &Path,
    idx: usize,
    spec: &StickerSpec,
    note: &str,
) -> PackItemResult {
    let ext = fallback_ext(spec.is_animated, spec.is_video);
    let name = format!("{idx:03}_orig.{ext}");
    let ok_copy = tokio::fs::copy(raw_path, tmpdir.join(&name)).await.is_ok();
    tokio::fs::remove_file(raw_path).await.ok();
    PackItemResult {
        index: idx,
        emoji: spec.emoji.clone(),
        src_format: ext.into(),
        ok: false,
        out_name: if ok_copy { name } else { "(누락)".into() },
        note: note.chars().take(100).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use teloxide::types::Seconds;

    #[test]
    fn delete_only_after_zip_parts_sent() {
        assert!(pack_send_succeeded(1, 0));
        assert!(pack_send_succeeded(2, 0));
        // 항목 일부 실패(manifest)는 성공으로 보지만 ZIP 자체가 안 나가면 삭제 금지.
        assert!(!pack_send_succeeded(0, 0));
        assert!(!pack_send_succeeded(1, 1));
        assert!(!pack_send_succeeded(2, 1));
    }

    #[tokio::test]
    async fn retry_notify_announces_deadline_then_clears() {
        let (tx, _rx) = watch::channel::<Option<Instant>>(None);
        let tx2 = tx.clone();
        let job = tokio::spawn(async move {
            let calls = AtomicUsize::new(0);
            with_retry_notify(
                "test",
                || {
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if n == 0 {
                            Err(RequestError::RetryAfter(Seconds::from_seconds(0)))
                        } else {
                            Ok(42u32)
                        }
                    }
                },
                Some(&tx2),
                None,
            )
            .await
        });
        // 10ms 간격으로 읽어 전이 순서를 기록한다. 값은 deadline이라
        // is_some()으로만 비교한다.
        let mut seen = vec![tx.borrow().is_some()];
        for _ in 0..500 {
            if job.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            let v = tx.borrow().is_some();
            if seen.last() != Some(&v) {
                seen.push(v);
            }
        }
        assert_eq!(job.await.unwrap().unwrap(), 42);
        // 대기 시작 Some(deadline) → 재시도 시작 None 순서로 알린다.
        assert_eq!(seen, vec![false, true, false]);
    }

    #[tokio::test]
    async fn retry_notify_without_channel_behaves_like_retry() {
        let calls = AtomicUsize::new(0);
        let r = with_retry_notify(
            "test",
            || {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        Err(RequestError::RetryAfter(Seconds::from_seconds(0)))
                    } else {
                        Ok(7u32)
                    }
                }
            },
            None,
            None,
        )
        .await;
        assert_eq!(r.unwrap(), 7);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn retry_notify_cancel_during_flood_sleep() {
        let (flood_tx, _flood_rx) = watch::channel::<Option<Instant>>(None);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let flood_tx2 = flood_tx.clone();
        let job = tokio::spawn(async move {
            let calls = AtomicUsize::new(0);
            with_retry_notify(
                "test",
                || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async move {
                        Err::<u32, _>(RequestError::RetryAfter(Seconds::from_seconds(300)))
                    }
                },
                Some(&flood_tx2),
                Some(cancel_rx),
            )
            .await
        });
        // 429 대기(301초)에 들어갔는지 확인한 뒤 취소한다.
        for _ in 0..100 {
            if flood_tx.borrow().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(flood_tx.borrow().is_some());
        cancel_tx.send(true).unwrap();
        let r = tokio::time::timeout(Duration::from_secs(5), job).await;
        let r = r.expect("취소 후 5초 안에 빠져나와야 한다").unwrap();
        assert!(matches!(r, Err(RetryError::Cancelled)));
    }

    #[tokio::test]
    async fn retry_notify_deadline_aggregates_max() {
        // 두 호출이 겹치면 deadline은 늦은 쪽으로 집계되고,
        // 먼저 끝난 쪽이 해제해도 늦은 쪽 대기가 지워지지 않는다.
        let (tx, _rx) = watch::channel::<Option<Instant>>(None);
        let short = {
            let tx = tx.clone();
            tokio::spawn(async move {
                let calls = AtomicUsize::new(0);
                with_retry_notify(
                    "short",
                    || {
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        async move {
                            if n == 0 {
                                Err(RequestError::RetryAfter(Seconds::from_seconds(0)))
                            } else {
                                Ok(1u32)
                            }
                        }
                    },
                    Some(&tx),
                    None,
                )
                .await
            })
        };
        short.await.unwrap().unwrap();
        // 짧은 대기가 끝난 뒤 채널은 해제돼 있다.
        assert!(tx.borrow().is_none());
        // 늦은 deadline이 먼저 잡히면 짧은 쪽이 덮어쓰지 않는다.
        let late = Instant::now() + Duration::from_secs(30);
        tx.send_replace(Some(late));
        {
            let tx = tx.clone();
            tokio::spawn(async move {
                let calls = AtomicUsize::new(0);
                with_retry_notify(
                    "short2",
                    || {
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        async move {
                            if n == 0 {
                                Err(RequestError::RetryAfter(Seconds::from_seconds(0)))
                            } else {
                                Ok(2u32)
                            }
                        }
                    },
                    Some(&tx),
                    None,
                )
                .await
            })
            .await
            .unwrap()
            .unwrap();
        }
        // 짧은 대기가 끝났어도 늦은 deadline은 살아 있다.
        let rest = tx.borrow().expect("deadline이 유지돼야 한다");
        assert!(rest > Instant::now() + Duration::from_secs(20));
    }

    #[test]
    fn links() {
        assert_eq!(
            parse_pack_input("https://t.me/addstickers/Animals"),
            Some("Animals".into())
        );
        assert_eq!(
            parse_pack_input("tg://addstickers?set=Animals"),
            Some("Animals".into())
        );
        assert_eq!(parse_pack_input("Animals"), Some("Animals".into()));
        assert_eq!(
            parse_pack_input("  Animals_123  "),
            Some("Animals_123".into())
        );
    }

    #[test]
    fn rejects() {
        assert_eq!(parse_pack_input("https://example.com/x"), None);
        assert_eq!(parse_pack_input("rm -rf /"), None);
        assert_eq!(parse_pack_input("a/b"), None);
        assert_eq!(parse_pack_input(""), None);
        assert_eq!(parse_pack_input("한글팩"), None);
        assert_eq!(parse_pack_input(&"x".repeat(65)), None);
    }

    #[test]
    fn button_data_limit() {
        assert!(pack_button_data("Animals").is_some());
        assert!(pack_button_data(&"a".repeat(62)).is_some()); // "p:"+62 = 64
        assert!(pack_button_data(&"a".repeat(63)).is_none());
    }

    #[test]
    fn manifest_counts() {
        let items = vec![
            PackItemResult {
                index: 1,
                emoji: "😀".into(),
                src_format: "static_webp".into(),
                ok: true,
                out_name: "001.png".into(),
                note: "".into(),
            },
            PackItemResult {
                index: 2,
                emoji: "".into(),
                src_format: "tgs".into(),
                ok: false,
                out_name: "002_orig.tgs".into(),
                note: "렌더 실패".into(),
            },
        ];
        let m = build_manifest("Animals", "동물 팩", &items);
        assert!(m.contains("총 개수: 2") && m.contains("성공: 1") && m.contains("실패: 1"));
        assert!(m.contains("001.png") && m.contains("002_orig.tgs"));
    }

    #[test]
    fn groups_split() {
        assert_eq!(plan_groups(&[100, 100, 100], 250), vec![(0, 2), (2, 3)]);
        assert_eq!(plan_groups(&[100], 1000), vec![(0, 1)]);
        assert_eq!(plan_groups(&[], 1000), vec![(0, 0)]);
    }

    #[test]
    fn zips_single_and_split() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir_all(&out).unwrap();
        let mut files = vec![];
        for i in 1..=3 {
            let p = dir.path().join(format!("{i:03}.gif"));
            std::fs::write(&p, vec![b'x'; 1000]).unwrap();
            files.push((format!("{i:03}.gif"), p));
        }
        let one = write_zips(&files[..1], "m", &out, "Animals", 45 * 1024 * 1024).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].file_name().unwrap(), "Animals.zip");
        let many = write_zips(&files, "m", &out, "Animals", 1500).unwrap();
        assert_eq!(many.len(), 3);
        assert_eq!(
            many[0].file_name().unwrap().to_string_lossy(),
            "Animals_part1.zip"
        );
        let last = std::fs::read(&many[2]).unwrap();
        assert!(last.windows(12).any(|w| w == b"manifest.txt"));
    }
}
