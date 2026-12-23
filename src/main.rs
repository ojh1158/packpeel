//! 진입점: 롱폴링 시작. 웹훅은 사용하지 않는다.
use std::io::Write;
use std::sync::Arc;

use packpeel_lib::config::Config;
use packpeel_lib::handlers::{on_callback, on_message, AppState};
use teloxide::dptree;
use teloxide::prelude::*;
use teloxide::{ApiError, RequestError};

/// 토큰과 다운로드 URL(file/bot...)이 로그에 남지 않게 가리는 writer.
struct RedactingWriter {
    inner: std::io::Stdout,
    token: Vec<u8>,
    pending: Vec<u8>,
}

impl RedactingWriter {
    fn stdout(token: &str) -> Self {
        Self {
            inner: std::io::stdout(),
            token: token.as_bytes().to_vec(),
            pending: vec![],
        }
    }
}

fn redact(mut line: Vec<u8>, token: &[u8]) -> Vec<u8> {
    if !token.is_empty() {
        let mut out = Vec::with_capacity(line.len());
        let mut rest = line.as_slice();
        while let Some(i) = find_sub(rest, token) {
            out.extend_from_slice(&rest[..i]);
            out.extend_from_slice(b"***TOKEN***");
            rest = &rest[i + token.len()..];
        }
        out.extend_from_slice(rest);
        line = out;
    }
    // api.telegram.org/file/bot<token>/... 전체를 마스킹한다.
    let marker = b"file/bot";
    let mut out = Vec::with_capacity(line.len());
    let mut rest = line.as_slice();
    while let Some(i) = find_sub(rest, marker) {
        out.extend_from_slice(&rest[..i + marker.len()]);
        rest = &rest[i + marker.len()..];
        let mut j = 0;
        while j < rest.len()
            && !matches!(rest[j], b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b'`')
        {
            j += 1;
        }
        out.extend_from_slice(b"***");
        rest = &rest[j..];
    }
    out.extend_from_slice(rest);
    out
}

fn find_sub(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

impl Write for RedactingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.pending.extend_from_slice(buf);
        while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=pos).collect();
            let red = redact(line, &self.token);
            self.inner.write_all(&red)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if !self.pending.is_empty() {
            let line = std::mem::take(&mut self.pending);
            let red = redact(line, &self.token);
            self.inner.write_all(&red)?;
        }
        self.inner.flush()
    }
}

fn init_logging(token: &str) {
    let token = token.to_string();
    let writer = move || RedactingWriter::stdout(&token);
    tracing_subscriber::fmt()
        .with_writer(writer)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
}

fn fatal(msg: &str) -> ! {
    tracing::error!("{msg}");
    std::process::exit(1);
}

#[tokio::main]
async fn main() {
    let config = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("설정 오류: {e}");
            std::process::exit(2);
        }
    };
    init_logging(&config.bot_token);

    match packpeel_lib::convert::check_ffmpeg(5) {
        Ok(first) => tracing::info!("{first}"),
        Err(e) => fatal(&format!("{e} (macOS: brew install ffmpeg)")),
    }
    if config.allowed_user_ids.is_empty() {
        tracing::warn!("ALLOWED_USER_IDS 가 비어 있어 누구에게도 응답하지 않습니다.");
    }

    let bot = Bot::new(&config.bot_token);

    // 웹훅이 설정돼 있으면 롱폴링이 동작하지 않는다. 임의로 지우지 않는다.
    match bot.get_webhook_info().await {
        Ok(info) if info.url.is_some() => {
            tracing::warn!("웹훅이 설정돼 있어 롱폴링이 동작하지 않습니다.");
            if config.allow_delete_webhook {
                tracing::warn!(
                    "ALLOW_DELETE_WEBHOOK=true 이므로 deleteWebhook 을 호출합니다(사용자 동의)."
                );
                if let Err(e) = bot.delete_webhook().await {
                    fatal(&format!("deleteWebhook 실패: {e}"));
                }
            } else {
                fatal("웹훅을 비운 뒤 다시 시작하세요. 자동 삭제는 하지 않습니다.");
            }
        }
        Ok(_) => {}
        Err(e) => fatal(&format!("getWebhookInfo 실패, 시작 중단: {e}")),
    }
    let bot_username = match bot.get_me().await {
        Ok(me) => {
            tracing::info!(
                "봇 시작: @{} id={}",
                me.username.as_deref().unwrap_or("-"),
                me.id.0
            );
            me.username.clone().unwrap_or_else(|| "packpeel_bot".into())
        }
        Err(e) => fatal(&format!("getMe 실패, 시작 중단: {e}")),
    };

    let mut app = AppState::new(config);
    app.bot_username = bot_username;
    let state = Arc::new(app);
    // dptree::entry()에 branch를 거는 정석 형태여야 한다. filter_message 체인에
    // branch를 붙이면 hint_allowed_updates가 callback_query를 못 봐서
    // getUpdates가 콜백 업데이트를 아예 받지 못한다.
    let handler = dptree::entry()
        .branch(Update::filter_message().endpoint(on_message))
        .branch(Update::filter_callback_query().endpoint(on_callback));

    Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![state])
        .default_handler(|upd: Arc<Update>| async move {
            tracing::debug!("처리하지 않은 업데이트: {}", upd.id.0);
        })
        .error_handler(Arc::new(|err: RequestError| async move {
            // 같은 봇을 두 프로세스가 폴링하면 409 충돌이 난다.
            if matches!(
                &err,
                RequestError::Api(ApiError::TerminatedByOtherGetUpdates)
            ) {
                tracing::error!(
                    "409 Conflict: 같은 봇을 다른 프로세스가 이미 폴링 중입니다. \
                     먼저 그 프로세스를 중지하세요."
                );
                std::process::exit(1);
            }
            tracing::error!("업데이트 처리 오류: {err}");
        }))
        .enable_ctrlc_handler()
        .build()
        .dispatch()
        .await;
}
