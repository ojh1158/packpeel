//! 단일 변환 + 팩 전체 옵션 버튼 상태 보관.
//!
//! 해상도/프레임/색 수 버튼용이다. 단일 변환은 원본 `file_id`와 현재 옵션을,
//! 팩 전체는 팩 이름과 현재 옵션을 서버 메모리에 두고, 짧은 토큰으로 키를 만든다.
//! `callback_data`는 단일 `opt:<토큰>:<항목>:<값>`, 팩 `popt:<토큰>:<항목>:<값>`,
//! 시작 `pgo:<토큰>` 형태(64바이트 제한 안쪽)다. 단일과 팩은 별도 스토어로
//! 보관해 상태가 섞이지 않는다. 만료·상한 규칙(1시간, 사용자당 20개)은 같다.
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use teloxide::types::{FileId, InlineKeyboardButton, InlineKeyboardMarkup};

use crate::convert::{ConvertOptions, StickerFormat};

/// 상태 보관 시간. 지나면 "다시 보내주세요"로 답한다.
pub const OPT_TTL: Duration = Duration::from_secs(3600);
/// 스토어별·사용자당 보관 상한. 넘으면 오래된 것부터 버린다.
pub const OPT_PER_USER: usize = 20;

/// 스토어 보관 항목 공용 규격.
pub trait StoreEntry {
    fn owner(&self) -> u64;
    fn created(&self) -> Instant;
    fn set_created(&mut self, t: Instant);
    /// insert 시 진행 상태 초기화(단일 busy / 팩 started 끄기).
    fn reset_state(&mut self);
}

#[derive(Debug, Clone)]
pub struct OptEntry {
    pub owner: u64,
    pub file_id: FileId,
    pub fmt: StickerFormat,
    pub emoji: String,
    pub set_name: Option<String>,
    pub opts: ConvertOptions,
    pub busy: bool,
    /// 마지막 결과 문서 메시지 ID. 재변환 시 지운다.
    pub result_msg_id: Option<i32>,
    pub created: Instant,
}

impl StoreEntry for OptEntry {
    fn owner(&self) -> u64 {
        self.owner
    }
    fn created(&self) -> Instant {
        self.created
    }
    fn set_created(&mut self, t: Instant) {
        self.created = t;
    }
    fn reset_state(&mut self) {
        self.busy = false;
    }
}

/// 팩 전체 옵션 보관 항목. `started`가 true면 이미 시작해서 중복 시작을 막는다.
#[derive(Debug, Clone)]
pub struct PackOptEntry {
    pub owner: u64,
    pub pack_name: String,
    pub opts: ConvertOptions,
    pub started: bool,
    /// ZIP 전송까지 성공하면 지울 링크 메시지 ID. 팩 버튼 경유면 없다.
    pub link_msg_id: Option<i32>,
    pub created: Instant,
}

impl PackOptEntry {
    /// 시작 시도. 이미 시작했으면 `false`를 돌려준다.
    pub fn try_start(&mut self) -> bool {
        if self.started {
            false
        } else {
            self.started = true;
            true
        }
    }
}

impl StoreEntry for PackOptEntry {
    fn owner(&self) -> u64 {
        self.owner
    }
    fn created(&self) -> Instant {
        self.created
    }
    fn set_created(&mut self, t: Instant) {
        self.created = t;
    }
    fn reset_state(&mut self) {
        self.started = false;
    }
}

pub struct OptionStore<E: StoreEntry> {
    next: AtomicU64,
    map: HashMap<String, E>,
}

impl<E: StoreEntry> OptionStore<E> {
    pub fn new() -> Self {
        Self {
            next: AtomicU64::new(1),
            map: HashMap::new(),
        }
    }

    fn evict_expired(&mut self) {
        let now = Instant::now();
        self.map
            .retain(|_, e| now.duration_since(e.created()) < OPT_TTL);
    }

    /// 보관하고 토큰(16진 8자)을 돌려준다. 만료분 정리 + 사용자당 상한 적용.
    pub fn insert(&mut self, mut entry: E) -> String {
        self.evict_expired();
        entry.set_created(Instant::now());
        entry.reset_state();
        let owner = entry.owner();
        // 사용자당 상한: 오래된 것부터 버린다.
        let mut owned: Vec<(String, Instant)> = self
            .map
            .iter()
            .filter(|(_, e)| e.owner() == owner)
            .map(|(k, e)| (k.clone(), e.created()))
            .collect();
        owned.sort_by_key(|(_, t)| *t);
        while owned.len() >= OPT_PER_USER {
            let (oldest, _) = owned.remove(0);
            self.map.remove(&oldest);
        }
        let token = format!("{:08x}", self.next.fetch_add(1, Ordering::SeqCst));
        self.map.insert(token.clone(), entry);
        token
    }

    /// 만료됐으면 지우고 `None`을 돌려준다(호출자는 만료 안내를 답한다).
    pub fn get(&mut self, token: &str) -> Option<&E> {
        let expired = self
            .map
            .get(token)
            .is_some_and(|e| e.created().elapsed() >= OPT_TTL);
        if expired {
            self.map.remove(token);
            return None;
        }
        self.map.get(token)
    }

    pub fn get_mut(&mut self, token: &str) -> Option<&mut E> {
        self.get(token)?;
        self.map.get_mut(token)
    }

    #[cfg(test)]
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.map.len()
    }
}

impl<E: StoreEntry> Default for OptionStore<E> {
    fn default() -> Self {
        Self::new()
    }
}

fn parse_triple(data: &str) -> Option<(String, char, String)> {
    let mut parts = data.splitn(3, ':');
    let token = parts.next()?;
    let field = parts.next()?;
    let value = parts.next()?;
    if token.is_empty() || token.len() > 16 || field.len() != 1 || value.is_empty() {
        return None;
    }
    let field = field.chars().next()?;
    if !matches!(field, 's' | 'f' | 'c') {
        return None;
    }
    Some((token.to_string(), field, value.to_string()))
}

/// `opt:`를 뗀 나머지 `<토큰>:<항목>:<값>`. 항목은 s(해상도)/f(프레임)/c(색)이다.
/// 전체 callback_data(`opt:` 포함)가 64바이트 안에 들어가는 것만 받는다.
pub fn parse_opt_data(data: &str) -> Option<(String, char, String)> {
    if data.len() + 4 > 64 {
        return None;
    }
    parse_triple(data)
}

/// `popt:`를 뗀 나머지. 형태는 단일과 같고 접두사만 다르다.
pub fn parse_pack_opt_data(data: &str) -> Option<(String, char, String)> {
    if data.len() + 5 > 64 {
        return None;
    }
    parse_triple(data)
}

/// 버튼 값 → 옵션 적용. 허용값이 아니면 `None`.
pub fn apply_opt_value(opts: &mut ConvertOptions, field: char, value: &str) -> bool {
    match field {
        's' => match value {
            "512" => opts.max_side = 512,
            "384" => opts.max_side = 384,
            "256" => opts.max_side = 256,
            _ => return false,
        },
        'f' => match value {
            "org" => opts.fps_cap = None,
            "24" => opts.fps_cap = Some(24),
            "20" => opts.fps_cap = Some(20),
            "15" => opts.fps_cap = Some(15),
            _ => return false,
        },
        'c' => match value {
            "256" => opts.max_colors = 256,
            "128" => opts.max_colors = 128,
            _ => return false,
        },
        _ => return false,
    }
    true
}

fn mark(cur: bool, label: &str) -> String {
    if cur {
        format!("✓ {label}")
    } else {
        label.to_string()
    }
}

fn size_row(opts: &ConvertOptions, token: &str, prefix: &str) -> Vec<InlineKeyboardButton> {
    ["512", "384", "256"]
        .iter()
        .map(|v| {
            let cur = opts.max_side == v.parse().unwrap_or(0);
            InlineKeyboardButton::callback(mark(cur, v), format!("{prefix}:{token}:s:{v}"))
        })
        .collect()
}

fn fps_row(opts: &ConvertOptions, token: &str, prefix: &str) -> Vec<InlineKeyboardButton> {
    [
        ("org", "원본"),
        ("24", "24fps"),
        ("20", "20fps"),
        ("15", "15fps"),
    ]
    .iter()
    .map(|(v, label)| {
        let cur = opts.fps_cap.map(|n| n.to_string()).as_deref() == Some(*v)
            || (opts.fps_cap.is_none() && *v == "org");
        InlineKeyboardButton::callback(mark(cur, label), format!("{prefix}:{token}:f:{v}"))
    })
    .collect()
}

fn color_row(opts: &ConvertOptions, token: &str, prefix: &str) -> Vec<InlineKeyboardButton> {
    ["256", "128"]
        .iter()
        .map(|v| {
            let cur = opts.max_colors == v.parse().unwrap_or(0);
            InlineKeyboardButton::callback(
                mark(cur, &format!("{v}색")),
                format!("{prefix}:{token}:c:{v}"),
            )
        })
        .collect()
}

/// 옵션 버튼 키보드. PNG(정적)면 해상도 행만, GIF면 3행 다 보여준다.
/// 팩 버튼 데이터가 있으면 마지막 행에 함께 둔다.
pub fn option_keyboard(
    fmt: StickerFormat,
    opts: &ConvertOptions,
    token: &str,
    pack_data: Option<&str>,
) -> InlineKeyboardMarkup {
    let gif = matches!(
        fmt,
        StickerFormat::AnimatedWebp | StickerFormat::Webm | StickerFormat::Tgs
    );
    let mut rows = vec![size_row(opts, token, "opt")];
    if gif {
        rows.push(fps_row(opts, token, "opt"));
        rows.push(color_row(opts, token, "opt"));
    }
    if let Some(data) = pack_data {
        rows.push(vec![InlineKeyboardButton::callback(
            "팩 전체 ZIP 받기",
            data,
        )]);
    }
    InlineKeyboardMarkup::new(rows)
}

/// 팩 전체 옵션 키보드. 팩은 GIF/PNG 혼합이라 3행 다 보여주고,
/// 마지막 행에 `시작하기`를 둔다.
pub fn pack_option_keyboard(opts: &ConvertOptions, token: &str) -> InlineKeyboardMarkup {
    let rows = vec![
        size_row(opts, token, "popt"),
        fps_row(opts, token, "popt"),
        color_row(opts, token, "popt"),
        vec![InlineKeyboardButton::callback(
            "시작하기",
            format!("pgo:{token}"),
        )],
    ];
    InlineKeyboardMarkup::new(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::StickerFormat;

    fn pack_entry(owner: u64) -> PackOptEntry {
        PackOptEntry {
            owner,
            pack_name: "Animals".into(),
            opts: ConvertOptions::default(),
            started: false,
            link_msg_id: Some(42),
            created: Instant::now(),
        }
    }

    #[test]
    fn pack_try_start_blocks_second() {
        let mut s: OptionStore<PackOptEntry> = OptionStore::new();
        let t = s.insert(pack_entry(1));
        assert!(s.get_mut(&t).unwrap().try_start());
        assert!(!s.get_mut(&t).unwrap().try_start());
    }

    #[test]
    fn pack_keyboard_has_start_row() {
        let kb = pack_option_keyboard(&ConvertOptions::default(), "tok12345");
        assert_eq!(kb.inline_keyboard.len(), 4);
        assert_eq!(kb.inline_keyboard[3].len(), 1);
        assert_eq!(kb.inline_keyboard[3][0].text, "시작하기");
        // popt 접두사 + ✓ 표시.
        let labels: Vec<&str> = kb.inline_keyboard[0]
            .iter()
            .map(|b| b.text.as_str())
            .collect();
        assert!(labels.contains(&"✓ 256"));
    }

    #[test]
    fn popt_parse_and_limit() {
        assert_eq!(
            parse_pack_opt_data("1a2b3c4d:f:24"),
            Some(("1a2b3c4d".into(), 'f', "24".into()))
        );
        assert_eq!(parse_pack_opt_data("1a2b3c4d:x:24"), None);
        // popt: 접두사(5자) 포함 64바이트 제한.
        assert!(parse_pack_opt_data("1a2b3c4d:s:512").is_some());
        assert_eq!(
            parse_pack_opt_data(&format!("{}:s:512", "f".repeat(54))),
            None
        );
    }

    #[test]
    fn single_and_pack_stores_are_independent() {
        let mut single: OptionStore<OptEntry> = OptionStore::new();
        let mut pack: OptionStore<PackOptEntry> = OptionStore::new();
        let t1 = single.insert(entry(1));
        let t2 = pack.insert(pack_entry(1));
        // 토큰이 같아도(둘 다 00000001) 서로 간섭하지 않는다.
        assert_eq!(t1, t2);
        assert!(single.get(&t1).is_some());
        assert!(pack.get(&t2).is_some());
        // 팩 쪽 만료가 단일 쪽에 영향을 주지 않는다.
        pack.map.get_mut(&t2).unwrap().created -= OPT_TTL + Duration::from_secs(1);
        assert!(pack.get(&t2).is_none());
        assert!(single.get(&t1).is_some());
    }

    fn entry(owner: u64) -> OptEntry {
        OptEntry {
            owner,
            file_id: FileId("f1".into()),
            fmt: StickerFormat::AnimatedWebp,
            emoji: String::new(),
            set_name: None,
            opts: ConvertOptions::default(),
            busy: false,
            result_msg_id: None,
            created: Instant::now(),
        }
    }

    #[test]
    fn token_is_short_hex() {
        let mut s = OptionStore::new();
        let t = s.insert(entry(1));
        assert_eq!(t.len(), 8);
        assert!(t.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(t, s.insert(entry(1)));
    }

    #[test]
    fn callback_data_fits_limit() {
        // 최장 조합도 64바이트 안에 든다.
        let d = format!("opt:{}:s:512", "ffffffff");
        assert!(d.len() <= 64);
        assert_eq!(
            parse_opt_data("1a2b3c4d:f:24"),
            Some(("1a2b3c4d".into(), 'f', "24".into()))
        );
        assert_eq!(parse_opt_data("1a2b3c4d:x:24"), None);
        assert_eq!(parse_opt_data(":f:24"), None);
        assert_eq!(parse_opt_data("garbage"), None);
        // 전체 길이가 64를 넘으면 거부한다.
        assert_eq!(parse_opt_data(&format!("{}:s:512", "f".repeat(60))), None);
    }

    #[test]
    fn apply_rejects_unknown_values() {
        let mut o = ConvertOptions::default();
        assert!(!apply_opt_value(&mut o, 's', "999"));
        assert!(!apply_opt_value(&mut o, 'f', "60"));
        assert!(!apply_opt_value(&mut o, 'c', "16"));
        assert_eq!(o, ConvertOptions::default());
        assert!(apply_opt_value(&mut o, 's', "256"));
        assert!(apply_opt_value(&mut o, 'f', "15"));
        assert!(apply_opt_value(&mut o, 'c', "128"));
        assert_eq!(
            o,
            ConvertOptions {
                max_side: 256,
                fps_cap: Some(15),
                max_colors: 128,
            }
        );
    }

    #[test]
    fn per_user_cap_evicts_oldest() {
        let mut s = OptionStore::new();
        for _ in 0..=OPT_PER_USER {
            s.insert(entry(7));
        }
        assert_eq!(s.len(), OPT_PER_USER);
        // 다른 사용자는 영향받지 않는다.
        s.insert(entry(8));
        assert_eq!(s.len(), OPT_PER_USER + 1);
    }

    #[test]
    fn expired_entry_reads_as_missing() {
        let mut s = OptionStore::new();
        let t = s.insert(entry(1));
        s.map.get_mut(&t).unwrap().created -= OPT_TTL + Duration::from_secs(1);
        assert!(s.get(&t).is_none());
        assert_eq!(s.len(), 0);
    }

    #[test]
    fn keyboard_png_has_resolution_only() {
        let kb = option_keyboard(
            StickerFormat::StaticWebp,
            &ConvertOptions::default(),
            "tok12345",
            None,
        );
        assert_eq!(kb.inline_keyboard.len(), 1);
        assert_eq!(kb.inline_keyboard[0].len(), 3);
    }

    #[test]
    fn keyboard_gif_marks_current() {
        let o = ConvertOptions {
            max_side: 256,
            fps_cap: Some(15),
            max_colors: 128,
        };
        let kb = option_keyboard(StickerFormat::Webm, &o, "tok12345", Some("p:Animals"));
        assert_eq!(kb.inline_keyboard.len(), 4);
        // 현재값에 ✓가 붙는다.
        let labels: Vec<&str> = kb.inline_keyboard[0]
            .iter()
            .map(|b| b.text.as_str())
            .collect();
        assert!(labels.contains(&"✓ 256"));
        assert!(labels.contains(&"512"));
    }
}
