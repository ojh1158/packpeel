//! `/create`: 디시콘·카카오 이모티콘 수집 → 텔레그램 스티커 팩 생성.
//!
//! 사이트 내부 API는 비공식이라 바뀔 수 있다. 실측 기준(2026-12-21):
//! - 디시콘: `POST https://dccon.dcinside.com/index/package_detail`
//!   (`X-Requested-With: XMLHttpRequest`, 본문 `ci_t=&package_idx=<ID>`)
//!   → `info.title`, `detail[] {title, ext, path}`.
//!   이미지: `https://dcimg5.dcinside.com/dccon.php?no=<path>` (+Referer).
//! - 카카오: `GET https://e.kakao.com/api/items/<slug>`
//!   → `hero.title`, `contents.items[] {thumbnailUrl, animatedUrl}`.
//!   animatedUrl 실측 포맷은 webp였다.
//! - 아카콘(arca.live)은 로그인 벽 때문에 범위 밖: 안내만 한다.
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use teloxide::prelude::*;
use teloxide::types::StickerFormat as TgFormat;
use teloxide::types::{ChatId, InlineKeyboardMarkup, InputFile, InputSticker, MessageId, UserId};
use teloxide::{ApiError, RequestError};
use tokio::sync::{mpsc, watch, Semaphore};

use std::sync::atomic::{AtomicUsize, Ordering};

use crate::convert::{detect_format, refine_format, run_ffmpeg, StickerFormat as CvFormat};
use crate::pack::{with_retry_notify, PackLimits, RetryError, PROGRESS_MIN_INTERVAL};

/// 텔레그램 팩 1개당 최대 스티커 수(Bot API 문서 기준).
pub const STICKERS_PER_PACK: usize = 120;
/// createNewStickerSet에 한 번에 넣을 수 있는 초기 스티커 수.
pub const INITIAL_STICKERS: usize = 50;
/// 정적 스티커 상한 512KB, 영상 스티커 상한 256KB.
pub const STATIC_MAX_BYTES: u64 = 512 * 1024;
pub const VIDEO_MAX_BYTES: u64 = 256 * 1024;
/// 콘 1개 다운로드 상한 10MB, 팩당 수집 상한 400개.
pub const ITEM_MAX_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_ITEMS: usize = 400;
/// 업로드 동시 실행 수. 팩 추가(addStickerToSet)는 순서 보호를 위해 순차 유지.
const UPLOAD_PARALLELISM: usize = 4;
/// 영상 스티커 길이 상한(초).
pub const VIDEO_MAX_SECS: f64 = 3.0;

const DCCON_HOST: &str = "dccon.dcinside.com";
const KAKAO_HOST: &str = "e.kakao.com";
const KAKAO_SHARE_HOST: &str = "emoticon.kakao.com";
const DCCON_IMG_REFERER: &str = "https://dccon.dcinside.com/";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Dccon {
        package_idx: String,
    },
    Kakao {
        slug: String,
    },
    /// 공유 링크. 실제 slug는 리다이렉트를 따라가야 알 수 있다.
    KakaoShare {
        url: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateRefusal {
    /// 사용법 오류. 그대로 사용자에게 보여줄 메시지.
    Invalid(String),
    /// 아카콘: 지원 범위 밖 안내.
    Arca,
}

impl std::fmt::Display for CreateRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(m) => write!(f, "{m}"),
            Self::Arca => write!(
                f,
                "아카콘(arca.live)은 로그인이 필요해서 지원하지 않습니다. \
                 디시콘이나 카카오 이모티콘 주소를 보내주세요."
            ),
        }
    }
}

pub const CREATE_USAGE: &str = "사용법: /create <주소>\n\
예: /create https://dccon.dcinside.com/#178070\n\
예: /create 178070\n\
예: /create https://e.kakao.com/t/comforting-green\n\
아카콘(arca.live)은 지원하지 않습니다.";

/// 입력 호스트 allowlist. 앵커·점 이스케이프 대신 완전 일치 비교를 쓴다.
fn allowed_input_host(host: &str) -> bool {
    matches!(host, DCCON_HOST | KAKAO_HOST | KAKAO_SHARE_HOST)
}

fn is_arca_host(host: &str) -> bool {
    host == "arca.live" || host.ends_with(".arca.live")
}

/// 다운로드 최종 호스트 allowlist.
fn allowed_image_host(host: &str) -> bool {
    if host == "item.kakaocdn.net" {
        return true;
    }
    if let Some(rest) = host.strip_suffix(".dcinside.com") {
        // dcimg1~5. "dcimg" 뒤는 전부 숫자여야 한다("dcimgXdcinside" 우회 차단).
        if let Some(num) = rest.strip_prefix("dcimg") {
            return !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit());
        }
        return false;
    }
    false
}

fn slug_valid(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 128
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// `/create` 뒤 인자를 소스로 푼다. SSRF 방지는 호스트 allowlist가 맡는다.
pub fn parse_create_input(arg: &str) -> Result<Source, CreateRefusal> {
    let t = arg.trim();
    if t.is_empty() {
        return Err(CreateRefusal::Invalid(CREATE_USAGE.into()));
    }
    if t.len() > 512 || t.contains('\n') {
        return Err(CreateRefusal::Invalid("주소가 너무 깁니다.".into()));
    }
    // 순수 숫자는 디시콘 패키지 번호로 받는다.
    if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
        if t.len() > 10 {
            return Err(CreateRefusal::Invalid("패키지 번호가 이상합니다.".into()));
        }
        return Ok(Source::Dccon {
            package_idx: t.to_string(),
        });
    }
    if !t.contains("://") {
        return Err(CreateRefusal::Invalid(CREATE_USAGE.into()));
    }
    let url = reqwest::Url::parse(t)
        .map_err(|_| CreateRefusal::Invalid("주소를 해석할 수 없습니다.".into()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(CreateRefusal::Invalid("http(s) 주소만 받습니다.".into()));
    }
    // 포트는 받지 않는다. userinfo(@)가 있으면 host()는 실제 호스트만 돌려준다.
    if url.port().is_some() {
        return Err(CreateRefusal::Invalid(
            "포트가 있는 주소는 받지 않습니다.".into(),
        ));
    }
    let host = url.host_str().unwrap_or("").to_lowercase();
    if is_arca_host(&host) {
        return Err(CreateRefusal::Arca);
    }
    if !allowed_input_host(&host) {
        return Err(CreateRefusal::Invalid(CREATE_USAGE.into()));
    }
    match host.as_str() {
        DCCON_HOST => {
            // 해시가 패키지 번호다. fragment가 없으면 마지막 경로 조각을 본다.
            let frag = url.fragment().unwrap_or("").trim();
            let id = if !frag.is_empty() && frag.bytes().all(|b| b.is_ascii_digit()) {
                frag.to_string()
            } else {
                url.path_segments()
                    .map(|s| {
                        s.filter(|p| !p.is_empty())
                            .collect::<Vec<_>>()
                            .pop()
                            .unwrap_or("")
                            .to_string()
                    })
                    .unwrap_or_default()
            };
            let id = id.trim();
            if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) || id.len() > 10 {
                return Err(CreateRefusal::Invalid(
                    "디시콘 주소에서 패키지 번호를 찾지 못했습니다. \
                     예: https://dccon.dcinside.com/#178070"
                        .into(),
                ));
            }
            Ok(Source::Dccon {
                package_idx: id.to_string(),
            })
        }
        KAKAO_HOST => {
            let segs: Vec<&str> = url
                .path_segments()
                .map(|s| s.filter(|p| !p.is_empty()).collect())
                .unwrap_or_default();
            // /t/<slug>
            if segs.len() >= 2 && segs[0] == "t" && slug_valid(segs[1]) {
                Ok(Source::Kakao {
                    slug: segs[1].to_string(),
                })
            } else {
                Err(CreateRefusal::Invalid(
                    "카카오 주소 형식이 아닙니다. 예: https://e.kakao.com/t/comforting-green"
                        .into(),
                ))
            }
        }
        _ => {
            // emoticon.kakao.com 공유 링크: 리다이렉트를 따라가서 slug를 얻는다.
            Ok(Source::KakaoShare {
                url: url.to_string(),
            })
        }
    }
}

/// 소문자·숫자·밑줄로 바꾸고 연속 밑줄을 접고 양끝 밑줄을 뗀다.
fn sanitize_fragment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_underscore = true; // 앞쪽 밑줄도 접는다.
    for ch in s.chars().flat_map(|c| c.to_lowercase()) {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_underscore = false;
        } else if !prev_underscore {
            out.push('_');
            prev_underscore = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

fn fnv1a(s: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in s.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// 이름 충돌 시 바꿔 재시도할 짧은 해시(16진 4자).
pub fn short_hash(tag: &str, origin: &str, attempt: u32) -> String {
    format!(
        "{:04x}",
        fnv1a(&format!("{tag}|{origin}|{attempt}")) & 0xffff
    )
}

/// 팩 이름 규칙(공식 Bot API): 영문 시작, 영문·숫자·밑줄만, 연속 밑줄 금지,
/// 1~64자, `_by_<봇username>` 접미사.
pub fn is_valid_create_pack_name(name: &str, bot_username: &str) -> bool {
    if name.is_empty() || name.len() > 64 || !name.is_ascii() {
        return false;
    }
    let mut first = true;
    let mut prev_underscore = false;
    for b in name.bytes() {
        if first {
            if !b.is_ascii_alphabetic() {
                return false;
            }
            first = false;
        }
        if !(b.is_ascii_alphanumeric() || b == b'_') {
            return false;
        }
        if b == b'_' {
            if prev_underscore {
                return false;
            }
            prev_underscore = true;
        } else {
            prev_underscore = false;
        }
    }
    let suffix = format!("_by_{}", bot_username.to_lowercase());
    name.ends_with(&suffix)
}

/// `<소스>_<원본ID>_<짧은해시>_by_<봇>` 형태. 64자를 넘기면 원본ID를 줄인다.
pub fn make_pack_name(tag: &str, origin_id: &str, hash: &str, bot_username: &str) -> String {
    let bot = sanitize_fragment(bot_username);
    let bot = if bot.is_empty() {
        "bot".to_string()
    } else {
        bot
    };
    let suffix = format!("_by_{bot}");
    // sanitize 결과가 비면(한글 ID 등) 그 자리는 뺀다. 빈 자리 때문에 `__`이 생기면 안 된다.
    let parts: Vec<String> = [
        sanitize_fragment(tag),
        sanitize_fragment(origin_id),
        hash.to_string(),
    ]
    .into_iter()
    .filter(|p| !p.is_empty())
    .collect();
    let head = parts.join("_");
    let head = if head.is_empty() || !head.as_bytes()[0].is_ascii_alphabetic() {
        format!("s{head}")
    } else {
        head
    };
    let max_head = 64usize.saturating_sub(suffix.len()).max(8);
    // 원본ID 자리만 줄인다: `<tag>_<origin>_<hash>`에서 origin을 앞에서 자른다.
    let mut head = head;
    if head.len() > max_head {
        let parts: Vec<&str> = head.split('_').collect();
        if parts.len() >= 3 {
            let (tag_p, hash_p) = (parts[0], parts[parts.len() - 1]);
            let budget = max_head
                .saturating_sub(tag_p.len() + hash_p.len() + 2)
                .max(1);
            let origin: String = parts[1..parts.len() - 1].join("_");
            let cut: String = origin.chars().take(budget).collect();
            let cut = cut.trim_matches('_');
            let cut = if cut.is_empty() { "x" } else { cut };
            head = format!("{tag_p}_{cut}_{hash_p}");
        } else {
            head.truncate(max_head);
            while head.ends_with('_') {
                head.pop();
            }
        }
        if head.is_empty() {
            head = format!("s_{hash}");
        }
    }
    format!("{head}{suffix}")
}

/// 팩 제목 64자 자르기(문자 단위).
pub fn truncate_title(s: &str) -> String {
    const MAX: usize = 64;
    if s.chars().count() <= MAX {
        return s.to_string();
    }
    s.chars().take(MAX).collect()
}

/// 120개 초과면 팩을 나눈다. 반환: (이름 접미사, 제목 접미사).
pub fn split_plan(total: usize) -> Vec<(String, String)> {
    if total <= STICKERS_PER_PACK {
        return vec![(String::new(), String::new())];
    }
    let parts = total.div_ceil(STICKERS_PER_PACK);
    (1..=parts)
        .map(|i| (format!("_{i}"), format!(" ({i}/{parts})")))
        .collect()
}

/// 순서 버퍼 슬롯. 변환·업로드 판정이 끝나기 전엔 `Pending`이다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Pending,
    Ready,
    Failed,
    /// 팩 생성에 들어갔거나 추가로 전송된 슬롯. 순서상 건너뛴다.
    Done,
}

/// 팩 생성 판정 결과(구간 로컬 인덱스).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateTake {
    /// 아직 만들 때가 아니다(연속 판정 부족).
    Wait,
    /// 구간 전체 판정이 끝났는데 쓸 스티커가 하나도 없다. 팩을 건너뛴다.
    Skip,
    /// 팩을 만든다. 최대 50개, 원본 순서대로.
    Take(Vec<usize>),
}

/// 추가 단계 pop 결과(구간 로컬 인덱스).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddPop {
    /// 다음 순서 슬롯 판정이 아직이다.
    Wait,
    /// 구간 추가가 끝났다.
    Finished,
    /// 이 슬롯을 `addStickerToSet`으로 보낸다.
    Add(usize),
}

/// 구간별 순서 버퍼. 네트워크 없이 테스트할 수 있는 순수 로직이다.
///
/// - 팩 생성: 구간 시작부터 순서대로 이어지는 성공 50개가 모이면 만든다
///   (`INITIAL_STICKERS`). 실패는 건너뛰고 세지 않는다. 50 성공이 안 모이면
///   구간 전체 판정이 끝날 때까지 기다렸다가 최대 50개를 원본 순서대로
///   `createNewStickerSet`에 넣는다.
/// - 추가: 생성 뒤 다음 순서 슬롯이 준비되는 대로 `Add`로 꺼낸다.
///   실패 슬롯은 건너뛴다(실패 때문에 연속 구간이 막히지 않는다).
pub struct OrderBuffer {
    slots: Vec<Slot>,
    created: bool,
    add_cursor: usize,
}

impl OrderBuffer {
    pub fn new(len: usize) -> Self {
        Self {
            slots: vec![Slot::Pending; len],
            created: false,
            add_cursor: 0,
        }
    }

    /// 판정 도착. 같은 슬롯 중복 판정은 무시한다.
    pub fn decide(&mut self, idx: usize, ok: bool) {
        if idx < self.slots.len() && self.slots[idx] == Slot::Pending {
            self.slots[idx] = if ok { Slot::Ready } else { Slot::Failed };
        }
    }

    /// 구간 시작부터 연속으로 판정이 끝난 개수.
    pub fn leading_run(&self) -> usize {
        self.slots
            .iter()
            .position(|s| *s == Slot::Pending)
            .unwrap_or(self.slots.len())
    }

    pub fn create_take(&mut self) -> CreateTake {
        if self.created {
            return CreateTake::Wait;
        }
        let run = self.leading_run();
        let oks: usize = self.slots[..run]
            .iter()
            .filter(|s| **s == Slot::Ready)
            .count();
        // 성공 50개가 모이거나 구간 전체 판정이 끝나야 만든다.
        // 실패는 건너뛰되, 앞쪽 미판정 때문에 순서가 끊기면 기다린다.
        if oks < INITIAL_STICKERS && run < self.slots.len() {
            return CreateTake::Wait;
        }
        let mut take = vec![];
        for (i, s) in self.slots.iter_mut().enumerate().take(run) {
            if take.len() >= INITIAL_STICKERS {
                break;
            }
            if *s == Slot::Ready {
                *s = Slot::Done;
                take.push(i);
            }
        }
        // take가 비려면 구간 전체가 실패 판정인 경우뿐이다.
        if take.is_empty() {
            debug_assert_eq!(run, self.slots.len());
            return CreateTake::Skip;
        }
        self.created = true;
        CreateTake::Take(take)
    }

    pub fn pop_add(&mut self) -> AddPop {
        if !self.created {
            return AddPop::Wait;
        }
        while self.add_cursor < self.slots.len() {
            match self.slots[self.add_cursor] {
                Slot::Pending => return AddPop::Wait,
                Slot::Ready => {
                    self.slots[self.add_cursor] = Slot::Done;
                    let i = self.add_cursor;
                    self.add_cursor += 1;
                    return AddPop::Add(i);
                }
                Slot::Failed | Slot::Done => {
                    self.add_cursor += 1;
                }
            }
        }
        AddPop::Finished
    }
}

/// 원본 alt/이름에서 텔레그램 keywords를 만든다: 최대 20개, 합쳐 64자 이내.
pub fn keywords_for(alt: Option<&str>) -> Vec<String> {
    const MAX_ITEMS: usize = 20;
    const MAX_TOTAL: usize = 64;
    let Some(alt) = alt else { return vec![] };
    let mut out = vec![];
    let mut total = 0usize;
    for w in alt.split_whitespace().take(MAX_ITEMS + 1) {
        if out.len() >= MAX_ITEMS {
            break;
        }
        let wlen = w.chars().count();
        if w.is_empty() || wlen > MAX_TOTAL {
            continue;
        }
        if total + wlen > MAX_TOTAL {
            break;
        }
        total += wlen;
        out.push(w.to_string());
    }
    out
}

// ---------- 수집 ----------

/// 수집된 콘 1개.
#[derive(Debug, Clone)]
pub struct EmoteItem {
    /// 정지 이미지 URL.
    pub image_url: String,
    /// 움직임 URL(있으면). 없으면 정지로 취급한다.
    pub animated_url: Option<String>,
    /// 원본 alt/이름. keywords 재료다.
    pub alt: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PackSource {
    pub title: String,
    pub items: Vec<EmoteItem>,
    /// 팩 이름용 태그(dccon/kakao)와 원본 ID.
    pub tag: String,
    pub origin_id: String,
}

fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::limited(5))
        .user_agent("packpeel-bot/0.1")
        .build()
        .map_err(|e| format!("HTTP 클라이언트 생성 실패: {e}"))
}

/// 리다이렉트 뒤 최종 URL의 호스트가 수집 허용 범위인지 확인한다.
fn check_final_url(url: &reqwest::Url, what: &str) -> Result<(), String> {
    let host = url.host_str().unwrap_or("").to_lowercase();
    let ok = host == DCCON_HOST || host == KAKAO_HOST || allowed_image_host(&host);
    if what == "api" {
        if host != KAKAO_HOST {
            return Err("리다이렉트 후 호스트가 바뀌었습니다.".into());
        }
        return Ok(());
    }
    if !ok {
        return Err("리다이렉트 후 호스트가 허용 범위를 벗어났습니다.".into());
    }
    Ok(())
}

fn err_text(msg: &str, url: &str) -> String {
    // URL 쿼리(서명 key 가능)는 로그·메시지에 그대로 두지 않는다.
    let short = url.split('?').next().unwrap_or(url);
    let short: String = short.chars().take(80).collect();
    format!("{msg} ({short})")
}

async fn fetch_dccon(client: &reqwest::Client, package_idx: &str) -> Result<PackSource, String> {
    let post = |cookie: Option<String>| async move {
        let mut req = client
            .post("https://dccon.dcinside.com/index/package_detail")
            .header("X-Requested-With", "XMLHttpRequest")
            .header("Referer", DCCON_IMG_REFERER)
            .form(&[("ci_t", ""), ("package_idx", package_idx)]);
        if let Some(c) = cookie {
            req = req.header("Cookie", c);
        }
        req.send().await
    };
    let parse = |text: &str| -> Option<PackSource> {
        let v: serde_json::Value = serde_json::from_str(text).ok()?;
        let info = v.get("info")?;
        let title = info
            .get("title")
            .and_then(|t| t.as_str())
            .unwrap_or("디시콘")
            .to_string();
        let detail = v.get("detail")?.as_array()?;
        if detail.is_empty() {
            return None;
        }
        let mut items = vec![];
        for d in detail {
            let path = d.get("path")?.as_str()?;
            if path.is_empty() {
                continue;
            }
            items.push(EmoteItem {
                image_url: format!("https://dcimg5.dcinside.com/dccon.php?no={path}"),
                animated_url: None,
                alt: d
                    .get("title")
                    .and_then(|t| t.as_str())
                    .map(|s| s.to_string()),
            });
        }
        if items.is_empty() {
            return None;
        }
        Some(PackSource {
            title,
            items,
            tag: "dccon".into(),
            origin_id: package_idx.to_string(),
        })
    };

    let resp = post(None)
        .await
        .map_err(|e| format!("디시콘 정보를 가져오지 못했습니다: {e}"))?;
    let text = resp
        .text()
        .await
        .map_err(|e| format!("디시콘 응답을 읽지 못했습니다: {e}"))?;
    if let Some(src) = parse(&text) {
        return Ok(src);
    }
    // CSRF 토큰이 필요해진 경우: 메인 페이지를 먼저 GET해서 쿠키를 받는다.
    let main = client
        .get("https://dccon.dcinside.com/")
        .header("Referer", DCCON_IMG_REFERER)
        .send()
        .await
        .map_err(|e| format!("디시콘 메인 페이지를 열지 못했습니다: {e}"))?;
    let mut ci_t = String::new();
    for val in main.headers().get_all(reqwest::header::SET_COOKIE) {
        if let Ok(s) = val.to_str() {
            for part in s.split(';') {
                let part = part.trim();
                if let Some(v) = part.strip_prefix("ci_t=") {
                    ci_t = v.to_string();
                }
            }
        }
    }
    drop(main);
    if ci_t.is_empty() {
        return Err("디시콘 정보를 가져오지 못했습니다(빈 응답).".into());
    }
    let resp = post(Some(format!("ci_t={ci_t}")))
        .await
        .map_err(|e| format!("디시콘 정보를 가져오지 못했습니다: {e}"))?;
    let text = resp
        .text()
        .await
        .map_err(|e| format!("디시콘 응답을 읽지 못했습니다: {e}"))?;
    parse(&text).ok_or_else(|| "디시콘 정보를 가져오지 못했습니다(빈 응답).".to_string())
}

async fn fetch_kakao_slug(client: &reqwest::Client, slug: &str) -> Result<PackSource, String> {
    let api = format!("https://e.kakao.com/api/items/{slug}");
    let resp = client
        .get(&api)
        .send()
        .await
        .map_err(|e| format!("카카오 정보를 가져오지 못했습니다: {e}"))?;
    check_final_url(resp.url(), "api")?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(format!("카카오 이모티콘을 찾지 못했습니다: {slug}"));
    }
    if !resp.status().is_success() {
        return Err(format!(
            "카카오 정보를 가져오지 못했습니다(HTTP {})",
            resp.status()
        ));
    }
    let text = resp
        .text()
        .await
        .map_err(|e| format!("카카오 응답을 읽지 못했습니다: {e}"))?;
    let v: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| err_text(&format!("카카오 응답 파싱 실패: {e}"), &api))?;
    let title = v
        .get("hero")
        .and_then(|h| h.get("title"))
        .and_then(|t| t.as_str())
        .unwrap_or("카카오 이모티콘")
        .to_string();
    let arr = v
        .get("contents")
        .and_then(|c| c.get("items"))
        .and_then(|i| i.as_array())
        .cloned()
        .unwrap_or_default();
    if arr.is_empty() {
        return Err("카카오 이모티콘 목록이 비어 있습니다.".into());
    }
    let mut items = vec![];
    for it in &arr {
        let thumb = it
            .get("thumbnailUrl")
            .and_then(|u| u.as_str())
            .unwrap_or("")
            .to_string();
        if thumb.is_empty() {
            continue;
        }
        let anim = it
            .get("animatedUrl")
            .and_then(|u| u.as_str())
            .map(|s| s.to_string());
        // animatedUrl이 썸네일과 같으면 정지 이미지다.
        let animated_url = anim.filter(|a| a != &thumb);
        items.push(EmoteItem {
            image_url: thumb,
            animated_url,
            alt: None,
        });
    }
    if items.is_empty() {
        return Err("카카오 이모티콘 목록이 비어 있습니다.".into());
    }
    Ok(PackSource {
        title,
        items,
        tag: "kakao".into(),
        origin_id: slug.to_string(),
    })
}

pub async fn fetch_source(source: &Source) -> Result<PackSource, String> {
    let client = http_client()?;
    match source {
        Source::Dccon { package_idx } => fetch_dccon(&client, package_idx).await,
        Source::Kakao { slug } => fetch_kakao_slug(&client, slug).await,
        Source::KakaoShare { url } => {
            let resp = client
                .get(url.as_str())
                .send()
                .await
                .map_err(|e| format!("공유 링크를 열지 못했습니다: {e}"))?;
            let final_url = resp.url().clone();
            drop(resp);
            let host = final_url.host_str().unwrap_or("").to_lowercase();
            if host != KAKAO_HOST {
                return Err("공유 링크에서 카카오 이모티콘을 찾지 못했습니다.".into());
            }
            let segs: Vec<&str> = final_url
                .path_segments()
                .map(|s| s.filter(|p| !p.is_empty()).collect())
                .unwrap_or_default();
            if segs.len() >= 2 && segs[0] == "t" && slug_valid(segs[1]) {
                fetch_kakao_slug(&client, segs[1]).await
            } else {
                Err("공유 링크에서 카카오 이모티콘을 찾지 못했습니다.".into())
            }
        }
    }
}

/// 이미지 1장을 내려받는다. 호스트 allowlist + 크기 상한을 지킨다.
pub async fn download_item(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    referer: Option<&str>,
) -> Result<String, String> {
    let parsed = reqwest::Url::parse(url).map_err(|_| "이미지 주소가 이상합니다.".to_string())?;
    let host = parsed.host_str().unwrap_or("").to_lowercase();
    if !allowed_image_host(&host) {
        return Err("허용되지 않은 이미지 호스트입니다.".into());
    }
    // 디시콘: dcimg5가 막히면 1~4를 시도한다.
    let mut candidates = vec![url.to_string()];
    if host.starts_with("dcimg") {
        let path_q = url.split_once(".com/").map(|x| x.1).unwrap_or("");
        for n in [5u8, 1, 2, 3, 4] {
            let c = format!("https://dcimg{n}.dcinside.com/{path_q}");
            if !candidates.contains(&c) {
                candidates.push(c);
            }
        }
    }
    let mut last_err = "다운로드 실패".to_string();
    for cand in &candidates {
        match download_once(client, cand, dest, referer).await {
            Ok(ct) => return Ok(ct),
            Err(e) => last_err = e,
        }
    }
    Err(err_text(&last_err, url))
}

async fn download_once(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    referer: Option<&str>,
) -> Result<String, String> {
    let parsed = reqwest::Url::parse(url).map_err(|_| "이미지 주소 오류".to_string())?;
    check_final_url(&parsed, "img")?;
    let mut req = client.get(url);
    if let Some(r) = referer {
        req = req.header("Referer", r);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("다운로드 실패: {e}"))?;
    check_final_url(resp.url(), "img")?;
    if !resp.status().is_success() {
        return Err(format!("다운로드 실패(HTTP {})", resp.status()));
    }
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if let Some(len) = resp.content_length() {
        if len > ITEM_MAX_BYTES {
            return Err(format!("파일이 너무 큼 ({len}B)"));
        }
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("다운로드 실패: {e}"))?;
    if bytes.len() as u64 > ITEM_MAX_BYTES {
        return Err(format!("파일이 너무 큼 ({}B)", bytes.len()));
    }
    if bytes.is_empty() {
        return Err("빈 파일".into());
    }
    tokio::fs::write(dest, &bytes)
        .await
        .map_err(|e| format!("저장 실패: {e}"))?;
    Ok(ct)
}

// ---------- 변환 ----------

/// 다운로드된 원본 분류.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrigKind {
    Static,
    Animated,
}

fn gif_frame_count(path: &Path) -> Option<usize> {
    use image::AnimationDecoder;
    let file = std::fs::File::open(path).ok()?;
    let dec = image::codecs::gif::GifDecoder::new(std::io::BufReader::new(file)).ok()?;
    let mut n = 0usize;
    for f in dec.into_frames() {
        if f.is_err() {
            return None;
        }
        n += 1;
        if n > 2 {
            break;
        }
    }
    Some(n)
}

fn classify_downloaded(path: &Path, head: &[u8]) -> Result<OrigKind, String> {
    if head.len() >= 6 && (&head[..6] == b"GIF87a" || &head[..6] == b"GIF89a") {
        return match gif_frame_count(path) {
            Some(n) if n >= 2 => Ok(OrigKind::Animated),
            Some(_) => Ok(OrigKind::Static),
            None => Err("gif를 읽지 못했습니다.".into()),
        };
    }
    if head.len() >= 8
        && (&head[..8] == b"\x89PNG\r\n\x1a\n"
            || (head.len() >= 3 && head[0] == 0xFF && head[1] == 0xD8 && head[2] == 0xFF))
    {
        return Ok(OrigKind::Static);
    }
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        let fmt = detect_format(head, false, false);
        return match fmt {
            Some(CvFormat::AnimatedWebp) => Ok(OrigKind::Animated),
            Some(CvFormat::StaticWebp) => Ok(OrigKind::Static),
            _ => Err("webp를 판정하지 못했습니다.".into()),
        };
    }
    // 애니메이션 webp인데 헤드가 짧아 청크를 못 본 경우 등: ffprobe로 보정한다.
    if head.len() >= 2 && head[0] == 0x1f && head[1] == 0x8b {
        return Err("압축 파일은 열지 않습니다.".into());
    }
    Err("지원하지 않는 이미지 형식입니다.".into())
}

/// 한 변 512px 스케일식. 작은 원본도 512까지 키운다(텔레그램 규정).
fn scale_512_arg() -> String {
    "scale=w='if(gt(iw,ih),512,-2)':h='if(gt(iw,ih),-2,512)':flags=lanczos".to_string()
}

/// 정적 원본 → PNG(512KB 초과면 WebP 재시도). 반환: (출력 경로, webp 여부).
async fn convert_static_item(
    src: &Path,
    dst_png: &Path,
    dst_webp: &Path,
    timeout_secs: u64,
) -> Result<PathBuf, String> {
    let vf = format!("{},format=rgba", scale_512_arg());
    run_ffmpeg(
        vec![
            OsString::from("-v"),
            OsString::from("error"),
            OsString::from("-i"),
            src.as_os_str().to_owned(),
            OsString::from("-vf"),
            OsString::from(vf),
            OsString::from("-frames:v"),
            OsString::from("1"),
            dst_png.as_os_str().to_owned(),
        ],
        timeout_secs,
    )
    .await
    .map_err(|e| format!("정적 변환 실패: {e}"))?;
    let size = std::fs::metadata(dst_png).map(|m| m.len()).unwrap_or(0);
    if size > 0 && size <= STATIC_MAX_BYTES {
        return Ok(dst_png.to_path_buf());
    }
    // WebP 손실 압축으로 재시도한다.
    for q in [75u8, 55] {
        let r = run_ffmpeg(
            vec![
                OsString::from("-v"),
                OsString::from("error"),
                OsString::from("-i"),
                src.as_os_str().to_owned(),
                OsString::from("-vf"),
                OsString::from(scale_512_arg()),
                OsString::from("-frames:v"),
                OsString::from("1"),
                OsString::from("-c:v"),
                OsString::from("libwebp"),
                OsString::from("-q:v"),
                OsString::from(q.to_string()),
                dst_webp.as_os_str().to_owned(),
            ],
            timeout_secs,
        )
        .await;
        if r.is_err() {
            std::fs::remove_file(dst_webp).ok();
            continue;
        }
        let size = std::fs::metadata(dst_webp).map(|m| m.len()).unwrap_or(0);
        if size > 0 && size <= STATIC_MAX_BYTES {
            std::fs::remove_file(dst_png).ok();
            return Ok(dst_webp.to_path_buf());
        }
    }
    Err(format!("정적 용량 초과({size}B)"))
}

async fn run_ffprobe_json(args: Vec<OsString>, timeout_secs: u64) -> Option<serde_json::Value> {
    let out = tokio::process::Command::new("ffprobe")
        .args(&args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output();
    let out = tokio::time::timeout(Duration::from_secs(timeout_secs), out)
        .await
        .ok()
        .and_then(|r| r.ok())?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn parse_rate(s: &str) -> Option<f64> {
    if let Some((a, b)) = s.split_once('/') {
        let (a, b): (f64, f64) = (a.parse().ok()?, b.parse().ok()?);
        if b > 0.0 {
            return Some(a / b);
        }
        return None;
    }
    s.parse().ok()
}

/// 영상 길이를 잰다(초). webp처럼 duration이 없는 컨테이너는
/// 프레임 수/프레임레이트로 어림한다. 모르면 None.
async fn probe_duration(path: &Path, timeout_secs: u64) -> Option<f64> {
    let args = vec![
        OsString::from("-v"),
        OsString::from("error"),
        OsString::from("-show_entries"),
        OsString::from("format=duration"),
        OsString::from("-show_entries"),
        OsString::from("stream=nb_frames,avg_frame_rate,duration"),
        OsString::from("-of"),
        OsString::from("json"),
        path.as_os_str().to_owned(),
    ];
    let v = run_ffprobe_json(args, timeout_secs).await?;
    if let Some(d) = v
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|d| d.as_str())
        .and_then(|d| d.parse::<f64>().ok())
        .filter(|d| *d > 0.0)
    {
        return Some(d);
    }
    let stream = v.get("streams")?.as_array()?.first()?;
    if let Some(d) = stream
        .get("duration")
        .and_then(|d| d.as_str())
        .and_then(|d| d.parse::<f64>().ok())
        .filter(|d| *d > 0.0)
    {
        return Some(d);
    }
    // webp는 avg_frame_rate가 실제 프레임 간격과 다를 수 있어
    // 프레임별 duration 합을 먼저 본다.
    if let Some(frames) = run_ffprobe_json(
        vec![
            OsString::from("-v"),
            OsString::from("error"),
            OsString::from("-show_entries"),
            OsString::from("frame=pkt_duration_time"),
            OsString::from("-of"),
            OsString::from("json"),
            path.as_os_str().to_owned(),
        ],
        timeout_secs,
    )
    .await
    .and_then(|v| v.get("frames").and_then(|f| f.as_array()).cloned())
    {
        let sum: f64 = frames
            .iter()
            .filter_map(|f| f.get("pkt_duration_time").and_then(|d| d.as_str()))
            .filter_map(|d| d.parse::<f64>().ok())
            .sum();
        if sum > 0.0 {
            return Some(sum);
        }
    }
    let rate = stream
        .get("avg_frame_rate")
        .and_then(|r| r.as_str())
        .and_then(parse_rate)
        .filter(|r| *r > 0.0)?;
    if let Some(n) = stream
        .get("nb_frames")
        .and_then(|n| n.as_str())
        .and_then(|n| n.parse::<f64>().ok())
        .filter(|n| *n > 0.0)
    {
        return Some(n / rate);
    }
    // nb_frames가 없으면 직접 센다(움짤은 보통 수십 프레임이라 싸다).
    let counted = run_ffprobe_json(
        vec![
            OsString::from("-v"),
            OsString::from("error"),
            OsString::from("-count_frames"),
            OsString::from("-show_entries"),
            OsString::from("stream=nb_read_frames,avg_frame_rate"),
            OsString::from("-of"),
            OsString::from("json"),
            path.as_os_str().to_owned(),
        ],
        timeout_secs,
    )
    .await?;
    let stream = counted.get("streams")?.as_array()?.first()?;
    let n = stream
        .get("nb_read_frames")
        .and_then(|n| n.as_str())
        .and_then(|n| n.parse::<f64>().ok())
        .filter(|n| *n > 0.0)?;
    let rate = stream
        .get("avg_frame_rate")
        .and_then(|r| r.as_str())
        .and_then(parse_rate)
        .filter(|r| *r > 0.0)?;
    Some(n / rate)
}

#[derive(Debug, Clone)]
pub struct VideoNote {
    /// 속도를 올려 3초에 맞췄는지.
    pub sped_up: bool,
    /// 2배속을 넘어 앞에서 자른 건지.
    pub cut: bool,
    pub fps: u32,
}

/// 움직이는 원본 → WebM VP9 alpha. 3초 초과는 기본 속도-up(최대 2배), 그 이상은 자른다.
async fn convert_animated_item(
    src: &Path,
    dst: &Path,
    timeout_secs: u64,
) -> Result<VideoNote, String> {
    let dur = probe_duration(src, timeout_secs.min(20)).await;
    // (fps, 자르기 여부): 3초 초과면 앞부분 6초까지는 속도-up, 그 뒤는 자른다.
    let mut plans: Vec<(u32, bool)> = vec![];
    match dur {
        None => {
            for fps in [30u32, 20, 15] {
                plans.push((fps, false));
            }
        }
        Some(d) if d <= VIDEO_MAX_SECS + 0.05 => {
            for fps in [30u32, 20, 15] {
                plans.push((fps, false));
            }
        }
        Some(d) if d <= 2.0 * VIDEO_MAX_SECS + 0.05 => {
            for fps in [30u32, 20, 15] {
                plans.push((fps, false));
            }
        }
        Some(_) => {
            for fps in [30u32, 20, 15] {
                plans.push((fps, true));
            }
        }
    }
    let (cut, base_fps) = (plans[0].1, plans[0].0);
    let speed: Option<f64> = match dur {
        Some(d) if !cut && d > VIDEO_MAX_SECS => Some(d / VIDEO_MAX_SECS),
        _ => None,
    };
    let mut last_err = "영상 변환 실패".to_string();
    for (fps, cut) in plans {
        for crf in [32u8, 40, 48, 56] {
            // NOTE(2026-12-21 실측): 이 맥의 ffmpeg 9.0.1 + libvpx-vp9 조합은
            // yuva420p 입력을 받아도 출력이 yuv420p로 떨어진다(불투명).
            // 체인은 alpha 유지 형태로 두되(인코더가 살리는 빌드에서는 산다),
            // 불투명 webm도 텔레그램 규격(512px·3초·256KB·VP9)을 만족하면
            // 업로드 자체는 막히지 않는다(실봇 미검증).
            // setpts를 fps보다 앞에 둬야 속도-up 후 프레임 샘플링이 맞는다.
            let mut vf = scale_512_arg();
            if let Some(s) = speed {
                vf.push_str(&format!(",setpts=PTS/{s:.6}"));
            } else if cut {
                vf.push_str(",setpts=PTS-STARTPTS");
            }
            vf.push_str(&format!(",fps={fps},format=rgba,format=yuva420p"));
            let mut args: Vec<OsString> = vec![
                OsString::from("-v"),
                OsString::from("error"),
                OsString::from("-i"),
                src.as_os_str().to_owned(),
                OsString::from("-vf"),
                OsString::from(vf),
                OsString::from("-an"),
                OsString::from("-c:v"),
                OsString::from("libvpx-vp9"),
                // 기본 cpu-used 0은 최고품질 모드라 느리다. 스티커는 4로 충분하고,
                // row-mt로 인코더 내부 멀티스레딩을 켠다.
                OsString::from("-cpu-used"),
                OsString::from("4"),
                OsString::from("-row-mt"),
                OsString::from("1"),
                OsString::from("-b:v"),
                OsString::from("0"),
                OsString::from("-crf"),
                OsString::from(crf.to_string()),
            ];
            // 길이 측정이 틀려도 STICKER_VIDEO_LONG으로 팩 전체가 죽지 않게
            // 출력 길이에 하드 캡을 건다(2026-12-21 실봇에서 재현).
            args.push(OsString::from("-t"));
            args.push(OsString::from("3"));
            args.push(dst.as_os_str().to_owned());
            // gif alpha는 디코딩 시 팔레트 투명도를 살린다.
            if let Err(e) = run_ffmpeg(args, timeout_secs).await {
                last_err = format!("영상 인코딩 실패: {e}");
                std::fs::remove_file(dst).ok();
                continue;
            }
            let size = std::fs::metadata(dst).map(|m| m.len()).unwrap_or(0);
            if size == 0 || size > VIDEO_MAX_BYTES {
                last_err = format!("영상 용량 초과({size}B, crf={crf}, fps={fps})");
                std::fs::remove_file(dst).ok();
                continue;
            }
            if let Some(od) = probe_duration(dst, timeout_secs.min(20)).await {
                if od > VIDEO_MAX_SECS + 0.1 {
                    last_err = format!("영상 길이 초과({od:.1}s)");
                    std::fs::remove_file(dst).ok();
                    continue;
                }
            }
            return Ok(VideoNote {
                sped_up: speed.is_some(),
                cut,
                fps,
            });
        }
        let _ = base_fps;
    }
    Err(last_err)
}

// ---------- 팩 생성 작업 ----------

pub struct CreateRequest {
    pub user_id: UserId,
    pub source: Source,
    pub bot_username: String,
}

#[derive(Debug, Clone)]
pub struct CreateItemResult {
    pub index: usize,
    pub alt: String,
    pub ok: bool,
    pub out_path: Option<PathBuf>,
    pub video: bool,
    pub note: String,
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
        Err(RequestError::Api(ApiError::MessageNotModified)) => {}
        Err(RequestError::Api(ApiError::MessageIdInvalid)) => {}
        Err(e) => tracing::debug!("진행률 갱신 실패(무시): {e}"),
    }
}

fn cancelled(rx: &watch::Receiver<bool>) -> bool {
    *rx.borrow()
}

async fn convert_one_item(
    client: &reqwest::Client,
    params: &PackLimits,
    item: &EmoteItem,
    idx: usize,
    tmpdir: &Path,
    referer: Option<&str>,
) -> CreateItemResult {
    let fail = |note: String| CreateItemResult {
        index: idx,
        alt: item.alt.clone().unwrap_or_default(),
        ok: false,
        out_path: None,
        video: false,
        note: note.chars().take(100).collect(),
    };
    let raw_path = tmpdir.join(format!("raw_{idx:03}.bin"));
    // 움직이면 animatedUrl, 없으면 정지 URL.
    let url = item.animated_url.as_deref().unwrap_or(&item.image_url);
    let _dl = match params.dl_sem.clone().acquire_owned().await {
        Ok(p) => p,
        Err(_) => return fail("다운로드 중단".into()),
    };
    let dl = download_item(client, url, &raw_path, referer).await;
    drop(_dl);
    if let Err(e) = dl {
        tracing::warn!("create 항목 다운로드 실패 #{idx}: {e}");
        return fail(e);
    }
    let head = tokio::fs::read(&raw_path).await.unwrap_or_default();
    let head: &[u8] = &head[..head.len().min(4096)];
    // gif/webp 단일 프레임은 정적으로 낸다(refine 판정 재사용).
    let kind = match classify_downloaded(&raw_path, head) {
        Ok(k) => k,
        Err(e) => {
            tokio::fs::remove_file(&raw_path).await.ok();
            return fail(e);
        }
    };
    let kind = match kind {
        OrigKind::Animated => {
            // webp인데 전부 같은 프레임이면 정지로.
            let fmt = detect_format(head, false, false);
            match fmt {
                Some(CvFormat::AnimatedWebp) => {
                    let refined = refine_format(
                        &raw_path,
                        CvFormat::AnimatedWebp,
                        params.convert_timeout_secs,
                    )
                    .await;
                    if refined == CvFormat::StaticWebp {
                        OrigKind::Static
                    } else {
                        OrigKind::Animated
                    }
                }
                _ => OrigKind::Animated,
            }
        }
        OrigKind::Static => OrigKind::Static,
    };
    let _cv = match params.cv_sem.clone().acquire_owned().await {
        Ok(p) => p,
        Err(_) => return fail("변환 중단".into()),
    };
    let res = match kind {
        OrigKind::Static => {
            let dst_png = tmpdir.join(format!("st_{idx:03}.png"));
            let dst_webp = tmpdir.join(format!("st_{idx:03}.webp"));
            match convert_static_item(&raw_path, &dst_png, &dst_webp, params.convert_timeout_secs)
                .await
            {
                Ok(p) => CreateItemResult {
                    index: idx,
                    alt: item.alt.clone().unwrap_or_default(),
                    ok: true,
                    out_path: Some(p),
                    video: false,
                    note: String::new(),
                },
                Err(e) => fail(e),
            }
        }
        OrigKind::Animated => {
            let dst = tmpdir.join(format!("st_{idx:03}.webm"));
            match convert_animated_item(&raw_path, &dst, params.convert_timeout_secs).await {
                Ok(note) => {
                    let mut extra = String::new();
                    if note.sped_up {
                        extra = format!("속도-up(fps {})", note.fps);
                    } else if note.cut {
                        extra = format!("앞 3초만(fps {})", note.fps);
                    }
                    CreateItemResult {
                        index: idx,
                        alt: item.alt.clone().unwrap_or_default(),
                        ok: true,
                        out_path: Some(dst),
                        video: true,
                        note: extra,
                    }
                }
                Err(e) => fail(e),
            }
        }
    };
    drop(_cv);
    tokio::fs::remove_file(&raw_path).await.ok();
    res
}

/// 업로드 완료 이벤트(1-based 전역 인덱스).
struct UploadEvent {
    index: usize,
    result: Result<InputSticker, String>,
}

/// 구간별 팩 생성 상태. 순서 버퍼(`buf`)는 구간별로 독립이고,
/// 팩 생성·추가 호출은 수집 루프 한 곳에서만 순차로 실행한다.
struct PartBuild {
    lo: usize,
    hi: usize,
    name_suf: String,
    title: String,
    buf: OrderBuffer,
    pack_name: Option<String>,
    finished: bool,
}

/// 진행률 표시용 단계별 카운터. 변환·업로드는 태스크가 직접 갱신해서
/// 수집 루프가 추가 호출·flood 대기에 묶여 있어도 화면이 얼지 않는다.
/// - converted/uploaded: 전체 항목 수까지 찬다(실패는 건너뛴 것으로 센다).
/// - added/upload_ok: 업로드 성공 항목만 센다. `추가` 표시의 분모는 upload_ok다.
#[derive(Default)]
struct PipeCounts {
    converted: AtomicUsize,
    uploaded: AtomicUsize,
    added: AtomicUsize,
    upload_ok: AtomicUsize,
}

/// 구간 버퍼를 순서대로 비운다: 팩 생성 조건이 차면 만들고,
/// 만들어진 팩에는 다음 순서 스티커가 준비되는 대로 추가한다.
/// 팩 생성·추가 호출은 여기서만 순차로 나간다(flood wait와 순서 보호).
#[allow(clippy::too_many_arguments)]
async fn drain_parts(
    bot: &Bot,
    user_id: UserId,
    tag: &str,
    origin_id: &str,
    bot_username: &str,
    flood_tx: Option<&watch::Sender<Option<Instant>>>,
    cancel_rx: &watch::Receiver<bool>,
    parts: &mut [PartBuild],
    stickers: &[Option<InputSticker>],
    fail_list: &mut Vec<String>,
    made_links: &mut Vec<String>,
    added: &AtomicUsize,
    ok_total: &mut usize,
) {
    for part in parts.iter_mut() {
        if part.finished {
            continue;
        }
        let lo = part.lo;
        let hi = part.hi;
        match part.buf.create_take() {
            CreateTake::Wait => {}
            CreateTake::Skip => {
                fail_list.push(format!("{}-{}구간: 업로드 전부 실패", lo + 1, hi));
                part.finished = true;
                continue;
            }
            CreateTake::Take(idxs) => {
                // 취소 뒤에는 새 팩 생성을 시작하지 않는다.
                if cancelled(cancel_rx) {
                    return;
                }
                // 이름 확보: 이미 있으면 해시를 바꿔 재시도한다.
                let mut pack_name = String::new();
                for attempt in 0..6u32 {
                    let origin = format!("{}{}", origin_id, part.name_suf);
                    let cand = make_pack_name(
                        tag,
                        &origin,
                        &short_hash(tag, &origin, attempt),
                        bot_username,
                    );
                    if !is_valid_create_pack_name(&cand, bot_username) {
                        continue;
                    }
                    let exists = match with_retry_notify(
                        "getStickerSet",
                        || async { bot.get_sticker_set(cand.clone()).await },
                        flood_tx,
                        Some(cancel_rx.clone()),
                    )
                    .await
                    {
                        Ok(_) => true,
                        // 취소 중이면 새 호출 없이 바로 빠져나간다.
                        Err(RetryError::Cancelled) => return,
                        Err(RetryError::Failed(_)) => false,
                    };
                    if !exists {
                        pack_name = cand;
                        break;
                    }
                }
                if pack_name.is_empty() {
                    fail_list.push(format!("{}-{}구간: 팩 이름 확보 실패", lo + 1, hi));
                    part.finished = true;
                    continue;
                }
                if cancelled(cancel_rx) {
                    return;
                }
                let first: Vec<InputSticker> = idxs
                    .iter()
                    .filter_map(|li| stickers[lo + li].clone())
                    .collect();
                let created = with_retry_notify(
                    "createNewStickerSet",
                    || async {
                        bot.create_new_sticker_set(
                            user_id,
                            pack_name.clone(),
                            part.title.clone(),
                            first.clone(),
                        )
                        .await
                    },
                    flood_tx,
                    Some(cancel_rx.clone()),
                )
                .await;
                match created {
                    Ok(_) => {
                        part.pack_name = Some(pack_name.clone());
                        made_links.push(format!("https://t.me/addstickers/{pack_name}"));
                        *ok_total += first.len();
                        added.fetch_add(first.len(), Ordering::SeqCst);
                    }
                    // flood 외 실패(초기 스티커 거부 등)도 구간 실패로 보고한다.
                    Err(RetryError::Cancelled) => return,
                    Err(RetryError::Failed(e)) => {
                        tracing::warn!("createNewStickerSet 실패 {pack_name}: {e}");
                        fail_list.push(format!("{}-{}구간: 팩 생성 실패({e})", lo + 1, hi));
                        part.finished = true;
                        continue;
                    }
                }
            }
        }
        if part.pack_name.is_none() {
            continue;
        }
        loop {
            match part.buf.pop_add() {
                AddPop::Wait => break,
                AddPop::Finished => {
                    part.finished = true;
                    break;
                }
                AddPop::Add(li) => {
                    if cancelled(cancel_rx) {
                        return;
                    }
                    let Some(st) = stickers[lo + li].clone() else {
                        continue;
                    };
                    added.fetch_add(1, Ordering::SeqCst);
                    let name = part.pack_name.clone().unwrap_or_default();
                    let format_dbg = format!("{:?}", st.format);
                    let r = with_retry_notify(
                        "addStickerToSet",
                        || async {
                            bot.add_sticker_to_set(user_id, name.clone(), st.clone())
                                .await
                        },
                        flood_tx,
                        Some(cancel_rx.clone()),
                    )
                    .await;
                    match r {
                        Ok(_) => *ok_total += 1,
                        Err(RetryError::Cancelled) => return,
                        Err(RetryError::Failed(e)) => {
                            tracing::warn!("addStickerToSet 실패 {name}: {e}");
                            fail_list.push(format!("구간 스티커 추가 실패({format_dbg})"));
                        }
                    }
                }
            }
        }
    }
}

/// 진행률 표시 태스크. 단계별 개수 + flood 대기 중이면 남은 초를 함께 보여준다.
/// 표시는 기존 2초 throttle을 지키고, flood 시작·해제 때만 즉시 갱신한다.
/// N은 고정값이 아니라 deadline에서 매 틱 다시 계산한 남은 초다.
/// `추가`의 분모는 전체가 아니라 업로드 성공 수(추가 대상 수)다.
/// 편집 호출 자체는 재시도 없이 1회만 나가서 표시가 flood를 키우지 않는다.
#[allow(clippy::too_many_arguments)]
async fn run_progress_display(
    bot: Bot,
    chat_id: ChatId,
    status_msg_id: MessageId,
    title: String,
    total: usize,
    counts: Arc<PipeCounts>,
    mut flood_rx: watch::Receiver<Option<Instant>>,
    flood_hits: Arc<AtomicUsize>,
    cancel_markup: InlineKeyboardMarkup,
) {
    let mut prog = Progress {
        last: Instant::now() - PROGRESS_MIN_INTERVAL,
        force: true,
    };
    let mut flood: Option<Instant> = None;
    loop {
        let mut force = false;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            r = flood_rx.changed() => {
                if r.is_err() {
                    break;
                }
                let v = *flood_rx.borrow();
                if flood.is_none() && v.is_some() {
                    flood_hits.fetch_add(1, Ordering::SeqCst);
                }
                flood = v;
                force = true;
            }
        }
        let c = counts.converted.load(Ordering::SeqCst);
        let u = counts.uploaded.load(Ordering::SeqCst);
        let a = counts.added.load(Ordering::SeqCst);
        let ok = counts.upload_ok.load(Ordering::SeqCst);
        let _ = ok;
        let mut text =
            format!("‘{title}’ 변환 {c}/{total} · 업로드 {u}/{total} · 추가 {a}/{total}");
        if let Some(deadline) = flood {
            let remain = deadline.saturating_duration_since(Instant::now()).as_secs();
            text.push_str(&format!("\n텔레그램 속도 제한으로 {remain}초 대기 중…"));
        }
        if force {
            prog.force = true;
        }
        edit_progress(
            &bot,
            chat_id,
            status_msg_id,
            &text,
            &mut prog,
            Some(cancel_markup.clone()),
        )
        .await;
    }
}

/// 같은 소스를 다시 `/create` 하면 새 팩이 또 생긴다(기존 팩 재사용은 범위 밖).
#[allow(clippy::too_many_arguments)]
/// 명령 메시지 삭제 판정. 취소 없이 팩 링크가 하나라도 나갔으면 true다.
/// 항목 일부 실패는 성공으로 본다.
fn create_links_sent(stopped_early: bool, cancelled: bool, links: usize) -> bool {
    !stopped_early && !cancelled && links > 0
}

pub async fn run_create_job(
    bot: Bot,
    params: PackLimits,
    req: CreateRequest,
    chat_id: ChatId,
    status_msg_id: MessageId,
    mut cancel_rx: watch::Receiver<bool>,
    cancel_markup: InlineKeyboardMarkup,
) -> bool {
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
    let client = match http_client() {
        Ok(c) => c,
        Err(e) => {
            bot.edit_message_text(chat_id, status_msg_id, e).await.ok();
            return false;
        }
    };

    edit_progress(
        &bot,
        chat_id,
        status_msg_id,
        "이모티콘 정보를 가져오는 중…",
        &mut prog,
        Some(cancel_markup.clone()),
    )
    .await;
    let mut src = match fetch_source(&req.source).await {
        Ok(s) => s,
        Err(e) => {
            bot.edit_message_text(chat_id, status_msg_id, format!("가져오기 실패: {e}"))
                .await
                .ok();
            return false;
        }
    };
    if src.items.is_empty() {
        bot.edit_message_text(chat_id, status_msg_id, "이모티콘이 비어 있습니다.")
            .await
            .ok();
        return false;
    }
    let truncated = src.items.len() > MAX_ITEMS;
    if truncated {
        src.items.truncate(MAX_ITEMS);
    }
    let total = src.items.len();
    let title_base = truncate_title(&src.title);
    let referer = match req.source {
        Source::Dccon { .. } => Some(DCCON_IMG_REFERER),
        _ => None,
    };
    prog.force = true;
    edit_progress(
        &bot,
        chat_id,
        status_msg_id,
        &format!("‘{title_base}’ {total}개 수집, 변환 중 0/{total}"),
        &mut prog,
        Some(cancel_markup.clone()),
    )
    .await;

    // ---------- 파이프라인: 변환 → 업로드 → 생성/추가를 겹쳐 실행 ----------
    // 변환 태스크가 결과를 mpsc로 흘려보내면 도착 즉시 업로드 태스크를 띄우고,
    // 구간별 순서 버퍼가 연속 판정을 모아 팩 생성·추가를 순차로 호출한다.
    // 팩 생성·추가 호출 자체는 아래 수집 루프 한 곳에서만 순차로 실행한다.
    let mut params = params;
    let (flood_tx, flood_rx) = watch::channel::<Option<Instant>>(None);
    params.flood_tx = Some(flood_tx.clone());

    let counts = Arc::new(PipeCounts::default());
    let flood_hits = Arc::new(AtomicUsize::new(0));
    let (conv_tx, mut conv_rx) = mpsc::unbounded_channel::<CreateItemResult>();
    let (up_tx, mut up_rx) = mpsc::unbounded_channel::<UploadEvent>();
    let up_sem = Arc::new(Semaphore::new(UPLOAD_PARALLELISM));

    // 구간 상태. 순서 버퍼는 구간별로 독립이다.
    let mut parts: Vec<PartBuild> = split_plan(total)
        .iter()
        .enumerate()
        .map(|(pi, (name_suf, title_suf))| {
            let lo = pi * STICKERS_PER_PACK;
            let hi = (lo + STICKERS_PER_PACK).min(total);
            let suffix_len = title_suf.chars().count();
            let base: String = title_base.chars().take(64 - suffix_len).collect();
            PartBuild {
                lo,
                hi,
                name_suf: name_suf.clone(),
                title: format!("{base}{title_suf}"),
                buf: OrderBuffer::new(hi - lo),
                pack_name: None,
                finished: false,
            }
        })
        .collect();
    let mut stickers: Vec<Option<InputSticker>> = vec![None; total];
    let mut fail_list: Vec<String> = vec![];
    let mut made_links: Vec<String> = vec![];
    let mut ok_total = 0usize;
    let mut converted = 0usize;
    let mut pending_uploads = 0usize;

    // 진행률 표시: `변환 n/전체 · 업로드 n/전체 · 추가 n/전체` + flood 대기 문구.
    let display_handle = tokio::spawn(run_progress_display(
        bot.clone(),
        chat_id,
        status_msg_id,
        title_base.clone(),
        total,
        counts.clone(),
        flood_rx,
        flood_hits.clone(),
        cancel_markup.clone(),
    ));

    // 변환 태스크: 결과를 채널로 흘려보낸다.
    // 카운터는 태스크가 직접 갱신해서 수집 루프가 추가 호출·flood 대기에
    // 묶여 있어도 변환·업로드 진행률이 얼지 않는다.
    let mut task_handles: Vec<tokio::task::JoinHandle<()>> = vec![];
    for (i, item) in src.items.iter().enumerate() {
        let client = client.clone();
        let params = params.clone();
        let tmpdir = tmpdir.clone();
        let item = item.clone();
        let cancel_rx = cancel_rx.clone();
        let conv_tx = conv_tx.clone();
        let counts = counts.clone();
        task_handles.push(tokio::spawn(async move {
            let idx = i + 1;
            // 취소 시 새 변환을 시작하지 않고 판정만 보낸다.
            let r = if cancelled(&cancel_rx) {
                CreateItemResult {
                    index: idx,
                    alt: item.alt.clone().unwrap_or_default(),
                    ok: false,
                    out_path: None,
                    video: false,
                    note: "취소됨".into(),
                }
            } else {
                convert_one_item(&client, &params, &item, idx, &tmpdir, referer).await
            };
            // 실패 항목은 업로드 단계를 건너뛴 것으로 센다.
            // 추가 파이프라인에는 업로드 성공 항목만 들어가 별도 처리 없다.
            counts.converted.fetch_add(1, Ordering::SeqCst);
            if !r.ok {
                counts.uploaded.fetch_add(1, Ordering::SeqCst);
            }
            let _ = conv_tx.send(r);
        }));
    }
    drop(conv_tx);

    let mut stopped_early = false;
    let mut conv_open = true;
    'collector: loop {
        if cancelled(&cancel_rx) {
            stopped_early = true;
            break 'collector;
        }
        tokio::select! {
            res = conv_rx.recv(), if conv_open => {
                // 변환 채널이 닫혀도 업로드가 남아 있으면 계속 수집한다.
                // 여기서 빠져나가면 아래 abort가 업로드 태스크를 전부 죽인다.
                let Some(r) = res else {
                    conv_open = false;
                    if pending_uploads == 0 { break 'collector }
                    continue 'collector;
                };
                // 단계 카운터는 태스크가 직접 갱신한다. 여기는 종료 조건용만 센다.
                converted += 1;
                let index = r.index;
                if !r.ok {
                    let pi = (index - 1) / STICKERS_PER_PACK;
                    let lo = parts[pi].lo;
                    parts[pi].buf.decide(index - 1 - lo, false);
                    fail_list.push(format!("{index}번: {}", r.note));
                } else if !cancelled(&cancel_rx) {
                    // 도착 즉시 업로드 태스크를 띄운다(4 병렬).
                    pending_uploads += 1;
                    let bot = bot.clone();
                    let params = params.clone();
                    let sem = up_sem.clone();
                    let up_tx = up_tx.clone();
                    let counts = counts.clone();
                    let cancel_rx = cancel_rx.clone();
                    let path = r.out_path.clone().unwrap();
                    let alt = r.alt.clone();
                    let video = r.video;
                    let user_id = req.user_id;
                    task_handles.push(tokio::spawn(async move {
                        let permit = sem.acquire_owned().await;
                        let ev = match permit {
                            Err(_) => UploadEvent {
                                index,
                                result: Err("업로드 중단".into()),
                            },
                            Ok(_permit) => {
                                // 세마포어를 기다리는 동안 취소됐으면 API를 호출하지 않는다.
                                if cancelled(&cancel_rx) {
                                    UploadEvent {
                                        index,
                                        result: Err("취소됨".into()),
                                    }
                                } else {
                                    let fmt = if video {
                                        TgFormat::Video
                                    } else {
                                        TgFormat::Static
                                    };
                                let up = with_retry_notify(
                                    "uploadStickerFile",
                                    || async {
                                        bot.upload_sticker_file(
                                            user_id,
                                            InputFile::file(&path),
                                            fmt.clone(),
                                        )
                                        .await
                                    },
                                    params.flood_tx.as_ref(),
                                    Some(cancel_rx.clone()),
                                )
                                .await;
                                match up {
                                    Ok(meta) => UploadEvent {
                                        index,
                                        result: Ok(InputSticker {
                                            sticker: InputFile::file_id(meta.id),
                                            format: fmt,
                                            emoji_list: vec!["😀".to_string()],
                                            mask_position: None,
                                            keywords: keywords_for(Some(&alt)),
                                        }),
                                    },
                                    Err(RetryError::Cancelled) => UploadEvent {
                                        index,
                                        result: Err("취소됨".into()),
                                    },
                                    Err(RetryError::Failed(e)) => {
                                        tracing::warn!(
                                            "uploadStickerFile 실패 #{index}: {e}"
                                        );
                                        UploadEvent {
                                            index,
                                            result: Err("업로드 실패".into()),
                                        }
                                    }
                                }
                                }
                            }
                        };
                        // 카운터는 여기서 직접 갱신한다. 수집 루프가 묶여 있어도
                        // 진행률 화면은 계속 움직인다.
                        counts.uploaded.fetch_add(1, Ordering::SeqCst);
                        if ev.result.is_ok() {
                            counts.upload_ok.fetch_add(1, Ordering::SeqCst);
                        }
                        let _ = up_tx.send(ev);
                    }));
                }
            }
            ev = up_rx.recv() => {
                // up_tx 원본은 루프가 들고 있어 None은 올 수 없다.
                let Some(ev) = ev else { continue };
                pending_uploads -= 1;
                let index = ev.index;
                let pi = (index - 1) / STICKERS_PER_PACK;
                let lo = parts[pi].lo;
                match ev.result {
                    Ok(st) => {
                        stickers[index - 1] = Some(st);
                        parts[pi].buf.decide(index - 1 - lo, true);
                    }
                    Err(note) => {
                        parts[pi].buf.decide(index - 1 - lo, false);
                        fail_list.push(format!("{index}번: {note}"));
                    }
                }
            }
            _ = cancel_rx.changed() => {
                // 취소 시 새 변환·업로드·추가를 시작하지 않는다.
                stopped_early = true;
                break 'collector;
            }
        }
        drain_parts(
            &bot,
            req.user_id,
            &src.tag,
            &src.origin_id,
            &req.bot_username,
            params.flood_tx.as_ref(),
            &cancel_rx,
            &mut parts,
            &stickers,
            &mut fail_list,
            &mut made_links,
            &counts.added,
            &mut ok_total,
        )
        .await;
        if converted == total && pending_uploads == 0 {
            break 'collector;
        }
    }
    // 취소로 끝났으면 진행 중이던 태스크를 멈춘다. 정상 종료면 이미 끝났다.
    // abort 뒤 join까지 기다려야 임시 폴더(tempdir)가 모든 태스크보다
    // 오래 산다. abort만 하고 함수를 빠져나가면 drop된 폴더에 쓰려는
    // 태스크가 남는다.
    for h in task_handles {
        h.abort();
        let _ = h.await;
    }
    display_handle.abort();
    let _ = display_handle.await;
    tracing::info!(
        "create 수집 종료: 변환 {converted}/{total}, flood 대기 {}회",
        flood_hits.load(Ordering::SeqCst),
    );

    if truncated {
        fail_list.push(format!("{MAX_ITEMS}개까지만 만들었습니다."));
    }

    let mut done_text = format!(
        "완료: ‘{title_base}’ 성공 {ok_total}/{total}개 (실패 {}개)",
        total - ok_total.min(total)
    );
    // 링크는 아래에서 팩마다 따로 보낸다(미리보기가 팩별로 뜨게).
    if !fail_list.is_empty() {
        let mut tail = String::from("\n실패:");
        for f in fail_list.iter().take(15) {
            let line = format!("\n- {f}");
            if done_text.len() + tail.len() + line.len() > 3500 {
                tail.push_str("\n- …");
                break;
            }
            tail.push_str(&line);
        }
        done_text.push_str(&tail);
    }
    if stopped_early {
        done_text.push_str("\n취소되어 중간에 멈췄습니다. 이미 만든 팩은 남습니다.");
    } else if cancelled(&cancel_rx) {
        done_text.push_str("\n취소 요청이 있었지만 팩 생성을 마쳤습니다. 이미 만든 팩은 남습니다.");
    }
    done_text.push_str("\n개인용으로만 쓰세요.");
    prog.force = true;
    edit_progress(&bot, chat_id, status_msg_id, &done_text, &mut prog, None).await;
    let mut links_sent = 0usize;
    for link in &made_links {
        if bot.send_message(chat_id, link.clone()).await.is_ok() {
            links_sent += 1;
        }
    }
    create_links_sent(stopped_early, cancelled(&cancel_rx), links_sent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_only_after_link_sent() {
        assert!(create_links_sent(false, false, 1));
        assert!(create_links_sent(false, false, 2));
        // 항목 일부 실패는 성공으로 보지만 아래는 삭제 금지.
        assert!(!create_links_sent(false, false, 0));
        assert!(!create_links_sent(true, false, 1));
        assert!(!create_links_sent(false, true, 1));
        assert!(!create_links_sent(true, true, 0));
    }

    #[test]
    fn parse_dccon_variants() {
        assert_eq!(
            parse_create_input("https://dccon.dcinside.com/new/1#178070"),
            Ok(Source::Dccon {
                package_idx: "178070".into()
            })
        );
        assert_eq!(
            parse_create_input("https://dccon.dcinside.com/#16758"),
            Ok(Source::Dccon {
                package_idx: "16758".into()
            })
        );
        assert_eq!(
            parse_create_input("178070"),
            Ok(Source::Dccon {
                package_idx: "178070".into()
            })
        );
    }

    #[test]
    fn parse_kakao() {
        assert_eq!(
            parse_create_input("https://e.kakao.com/t/comforting-green"),
            Ok(Source::Kakao {
                slug: "comforting-green".into()
            })
        );
        assert!(matches!(
            parse_create_input("https://emoticon.kakao.com/abc"),
            Ok(Source::KakaoShare { .. })
        ));
    }

    #[test]
    fn parse_rejects() {
        // 스킴 없음
        assert!(parse_create_input("dccon.dcinside.com/#1").is_err());
        // allowlist 밖
        assert!(parse_create_input("https://example.com/x").is_err());
        // SSRF: 겉보기 호스트와 실제 호스트가 다름
        assert!(parse_create_input("https://dccon.dcinside.com.evil.com/#178070").is_err());
        assert!(parse_create_input("https://evil.com/?x=dccon.dcinside.com").is_err());
        assert!(parse_create_input("https://dccon.dcinside.com@evil.com/#1").is_err());
        // 포트
        assert!(parse_create_input("https://e.kakao.com:8443/t/a").is_err());
        // 해시 없음
        assert!(parse_create_input("https://dccon.dcinside.com/").is_err());
        // 아카콘
        assert_eq!(
            parse_create_input("https://arca.live/b/abc/1"),
            Err(CreateRefusal::Arca)
        );
        // 빈 입력
        assert!(parse_create_input("").is_err());
        assert!(parse_create_input("/create").is_err());
    }

    #[test]
    fn image_host_allowlist() {
        assert!(allowed_image_host("dcimg5.dcinside.com"));
        assert!(allowed_image_host("dcimg1.dcinside.com"));
        assert!(allowed_image_host("item.kakaocdn.net"));
        assert!(!allowed_image_host("dcimg5.dcinside.com.evil.com"));
        assert!(!allowed_image_host("dcimgXdcinside.com"));
        assert!(!allowed_image_host("evil.com"));
        assert!(!allowed_image_host("dcinside.com"));
    }

    #[test]
    fn pack_name_rules() {
        let n = make_pack_name("dccon", "178070", "a1b2", "packpeel_bot");
        assert_eq!(n, "dccon_178070_a1b2_by_packpeel_bot");
        assert!(is_valid_create_pack_name(&n, "packpeel_bot"));
        // 한글 ID도 sanitize된다.
        let n2 = make_pack_name("kakao", "로그-햄스터!!", "00ff", "packpeel_bot");
        assert!(is_valid_create_pack_name(&n2, "packpeel_bot"));
        assert!(!n2.contains("__"));
        // 긴 slug는 64자로 잘린다.
        let n3 = make_pack_name("kakao", &"a".repeat(100), "00ff", "packpeel_bot");
        assert!(n3.len() <= 64);
        assert!(is_valid_create_pack_name(&n3, "packpeel_bot"));
        // 규칙 위반 케이스
        assert!(!is_valid_create_pack_name(
            "1abc_by_packpeel_bot",
            "packpeel_bot"
        ));
        assert!(!is_valid_create_pack_name(
            "a__b_by_packpeel_bot",
            "packpeel_bot"
        ));
        assert!(!is_valid_create_pack_name(
            "ab_by_other_bot",
            "packpeel_bot"
        ));
        assert!(!is_valid_create_pack_name(&"a".repeat(65), "packpeel_bot"));
    }

    #[test]
    fn split_counts() {
        assert_eq!(split_plan(10).len(), 1);
        assert_eq!(split_plan(120).len(), 1);
        let p = split_plan(121);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0], ("_1".to_string(), " (1/2)".to_string()));
        let p3 = split_plan(250);
        assert_eq!(p3.len(), 3);
        assert_eq!(p3[2].1, " (3/3)".to_string());
    }

    #[test]
    fn title_truncation() {
        assert_eq!(truncate_title("가").chars().count(), 1);
        let long = "가".repeat(100);
        assert_eq!(truncate_title(&long).chars().count(), 64);
    }

    #[test]
    fn keywords_cap() {
        assert!(keywords_for(None).is_empty());
        let many = (0..30)
            .map(|i| format!("w{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let k = keywords_for(Some(&many));
        assert!(k.len() <= 20);
        let joined: String = k.concat();
        assert!(joined.chars().count() <= 64);
        // 64자를 넘는 단어는 건너뛴다.
        assert!(keywords_for(Some(&"a".repeat(100))).is_empty());
    }

    #[test]
    fn hash_varies() {
        assert_ne!(short_hash("dccon", "1", 0), short_hash("dccon", "1", 1));
    }

    #[test]
    fn order_buffer_waits_for_leading_run() {
        let mut b = OrderBuffer::new(60);
        // 순서와 무관하게 판정이 와도 앞이 비면 만들지 않는다.
        for i in [5usize, 3, 10, 49] {
            b.decide(i, true);
        }
        assert_eq!(b.leading_run(), 0);
        assert_eq!(b.create_take(), CreateTake::Wait);
        for i in 0..50 {
            b.decide(i, true);
        }
        assert_eq!(b.leading_run(), 50);
        match b.create_take() {
            CreateTake::Take(v) => assert_eq!(v, (0..50).collect::<Vec<_>>()),
            other => panic!("예상과 다름: {other:?}"),
        }
        // 생성 뒤엔 다시 만들지 않는다.
        assert_eq!(b.create_take(), CreateTake::Wait);
    }

    #[test]
    fn order_buffer_skips_failures() {
        let mut b = OrderBuffer::new(60);
        for i in 0..50 {
            b.decide(i, i != 3 && i != 7); // 3, 7번 실패 → 성공 48개
        }
        // 성공 50개가 안 모이면 구간 전체 판정까지 기다린다.
        assert_eq!(b.create_take(), CreateTake::Wait);
        b.decide(50, true);
        b.decide(51, true); // 성공 50개 도달
        match b.create_take() {
            CreateTake::Take(v) => {
                assert_eq!(v.len(), 50);
                assert!(!v.contains(&3) && !v.contains(&7));
                assert_eq!(v[0], 0);
                assert_eq!(v[3], 4); // 실패를 건너뛰고 순서 유지
                assert_eq!(v[49], 51);
            }
            other => panic!("예상과 다름: {other:?}"),
        }
        // 추가 단계에서 실패 슬롯을 건너뛰고 순서대로 꺼낸다.
        for i in 52..60 {
            b.decide(i, true);
        }
        let mut adds = vec![];
        loop {
            match b.pop_add() {
                AddPop::Add(i) => adds.push(i),
                AddPop::Finished => break,
                AddPop::Wait => panic!("판정이 끝났는데 대기함"),
            }
        }
        let expected: Vec<usize> = (52..60).collect();
        assert_eq!(adds, expected);
    }

    #[test]
    fn order_buffer_success_prefix_skips_early_failures() {
        // 앞 10개 중 5개가 실패해도 성공 50개가 모이면 만든다.
        let mut b = OrderBuffer::new(120);
        for i in 0..10 {
            b.decide(i, i % 2 == 0);
        }
        for i in 10..55 {
            b.decide(i, true);
        }
        match b.create_take() {
            CreateTake::Take(v) => {
                assert_eq!(v.len(), 50);
                assert_eq!(v[0], 0);
                assert!(!v.contains(&1) && !v.contains(&3));
            }
            other => panic!("예상과 다름: {other:?}"),
        }
    }

    #[test]
    fn order_buffer_small_part_creates_when_all_decided() {
        // 50개 미만 구간: 전체 판정이 끝나야 만든다.
        let mut b = OrderBuffer::new(24);
        for i in 0..24 {
            b.decide(i, true);
            if i < 23 {
                assert_eq!(b.create_take(), CreateTake::Wait);
            }
        }
        match b.create_take() {
            CreateTake::Take(v) => assert_eq!(v.len(), 24),
            other => panic!("예상과 다름: {other:?}"),
        }
    }

    #[test]
    fn order_buffer_all_fail_skips_pack() {
        let mut b = OrderBuffer::new(10);
        for i in 0..10 {
            b.decide(i, false);
        }
        assert_eq!(b.create_take(), CreateTake::Skip);
        // 팩 없이 추가는 진행하지 않는다.
        assert_eq!(b.pop_add(), AddPop::Wait);
    }

    #[test]
    fn order_buffer_first50_take_rest_add() {
        // 120개 구간: 앞 50개로 팩을 만들고 나머지는 추가다.
        let mut b = OrderBuffer::new(120);
        for i in 0..50 {
            b.decide(i, true);
        }
        match b.create_take() {
            CreateTake::Take(v) => assert_eq!(v.len(), 50),
            other => panic!("예상과 다름: {other:?}"),
        }
        for i in 50..120 {
            b.decide(i, i % 10 != 0);
        }
        let mut adds = vec![];
        loop {
            match b.pop_add() {
                AddPop::Add(i) => adds.push(i),
                AddPop::Finished => break,
                AddPop::Wait => panic!("판정이 끝났는데 대기함"),
            }
        }
        let expected: Vec<usize> = (50..120).filter(|i| i % 10 != 0).collect();
        assert_eq!(adds, expected);
    }

    #[test]
    fn order_buffer_split_parts_are_independent() {
        // 250개 = 120 + 120 + 10. 구간 버퍼는 따로 돈다.
        for (len, decided) in [(120usize, 50usize), (120, 50), (10, 10)] {
            let mut b = OrderBuffer::new(len);
            for i in 0..decided {
                b.decide(i, true);
            }
            match b.create_take() {
                CreateTake::Take(v) => assert_eq!(v.len(), decided.min(50)),
                other => panic!("예상과 다름(len={len}): {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn probe_measures_generated_clip() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.webm");
        tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=64x64:rate=10:duration=2",
                "-c:v",
                "libvpx-vp9",
            ])
            .arg(&src)
            .status()
            .await
            .unwrap();
        let d = probe_duration(&src, 20).await.unwrap();
        assert!((d - 2.0).abs() < 0.2, "d={d}");
    }

    #[tokio::test]
    async fn probe_unknown_rate_is_none() {
        // tests/data/anim.webp: 2프레임, avg_frame_rate 0/0.
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data");
        assert!(probe_duration(&dir.join("anim.webp"), 20).await.is_none());
    }
}
