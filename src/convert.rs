//! 형식 판정과 변환. 외부 프로세스는 항상 인자 배열로 실행한다.
use std::ffi::{CString, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use thiserror::Error;

/// 단일 변환 옵션. 기본값: 256 축소만, fps 원본 유지, 256색.
/// (2026-12-22에 512에서 256으로 바꿨다. 큰 GIF가 수 MB까지 커지는 것을
/// 막기 위해서다. 512가 필요하면 옵션을 명시한다.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConvertOptions {
    /// 긴 변 상한(px). 원본보다 크면 확대하지 않고 그대로 둔다.
    pub max_side: u32,
    /// GIF 프레임 상한. `None`이면 fps 필터 없이 원본 타이밍 그대로.
    pub fps_cap: Option<u32>,
    /// GIF 팔레트 색 수 (256이면 `max_colors`를 생략해 기존과 동일).
    pub max_colors: u32,
}

impl Default for ConvertOptions {
    fn default() -> Self {
        Self {
            max_side: 256,
            fps_cap: None,
            max_colors: 256,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StickerFormat {
    StaticWebp,
    AnimatedWebp,
    Webm,
    /// 움직임 없는 webm(정적 그림을 영상 스티커로 만든 팩). PNG로 낸다.
    StaticVideo,
    Tgs,
}

impl StickerFormat {
    pub fn target_ext(self) -> &'static str {
        match self {
            Self::StaticWebp | Self::StaticVideo => ".png",
            Self::AnimatedWebp | Self::Webm | Self::Tgs => ".gif",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::StaticWebp => "static_webp",
            Self::AnimatedWebp => "animated_webp",
            Self::Webm => "webm",
            Self::StaticVideo => "static_webm",
            Self::Tgs => "tgs",
        }
    }
}

#[derive(Debug, Error)]
pub enum ConvertError {
    #[error("ffmpeg 실행 실패: {0}")]
    Ffmpeg(String),
    #[error("ffmpeg 을 찾을 수 없습니다")]
    FfmpegMissing,
    #[error("변환 타임아웃({0}s)")]
    Timeout(u64),
    #[error("출력 파일이 없거나 비어 있습니다: {0}")]
    EmptyOutput(String),
    #[error("지원하지 않는 형식입니다")]
    Unsupported,
    #[error("tgs 파싱 실패: {0}")]
    TgsParse(String),
    #[error("tgs 렌더 실패: {0}")]
    TgsRender(String),
    #[error("입출력 오류: {0}")]
    Io(String),
}

impl From<std::io::Error> for ConvertError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

/// 파일 시그니처(+Bot API 플래그)로 형식을 판정한다.
pub fn detect_format(data: &[u8], is_animated: bool, is_video: bool) -> Option<StickerFormat> {
    if data.len() >= 2 && data[0] == 0x1f && data[1] == 0x8b {
        return sniff_tgs(data);
    }
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        if is_video {
            return Some(StickerFormat::Webm);
        }
        // Bot API is_animated는 TGS 전용 플래그라 WebP 판정에 쓰지 않는다.
        // 청크를 제대로 걸어 ANIM/ANMF 청크나 VP8X 애니메이션 비트만 본다.
        let mut animated = false;
        let mut pos = 12usize;
        while pos + 8 <= data.len() {
            let fourcc = &data[pos..pos + 4];
            let size =
                u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
                    as usize;
            if fourcc == b"ANIM" || fourcc == b"ANMF" {
                animated = true;
                break;
            }
            if fourcc == b"VP8X" && pos + 8 < data.len() && data[pos + 8] & 0x02 != 0 {
                animated = true;
                break;
            }
            // 이미지 데이터 청크에 닿으면 더 볼 청크가 없다.
            if fourcc == b"VP8 " || fourcc == b"VP8L" {
                break;
            }
            pos += 8 + size + (size & 1);
        }
        return Some(if animated {
            StickerFormat::AnimatedWebp
        } else {
            StickerFormat::StaticWebp
        });
    }
    if data.len() >= 4 && data[0] == 0x1a && data[1] == 0x45 && data[2] == 0xdf && data[3] == 0xa3 {
        return Some(StickerFormat::Webm);
    }
    if is_animated {
        return Some(StickerFormat::Tgs);
    }
    if is_video {
        return Some(StickerFormat::Webm);
    }
    None
}

fn sniff_tgs(data: &[u8]) -> Option<StickerFormat> {
    use flate2::read::GzDecoder;
    use std::io::Read;
    let mut dec = GzDecoder::new(data);
    let mut buf = Vec::new();
    // 헤더 판정용으로 512바이트만 읽는다.
    let mut take = (&mut dec).take(512);
    if take.read_to_end(&mut buf).is_err() {
        return None;
    }
    let head = String::from_utf8_lossy(&buf);
    // Lottie JSON: "v"(버전)와 "fr"(프레임레이트) 키가 최상위에 있다.
    if head.contains("\"v\"") && head.contains("\"fr\"") {
        Some(StickerFormat::Tgs)
    } else {
        None
    }
}

fn ffmpeg_bin() -> OsString {
    OsString::from("ffmpeg")
}

/// argv 인자 배열로 ffmpeg를 실행한다. 타임아웃 시 프로세스를 종료한다.
pub async fn run_ffmpeg(args: Vec<OsString>, timeout_secs: u64) -> Result<(), ConvertError> {
    let mut child = tokio::process::Command::new(ffmpeg_bin())
        .args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                ConvertError::FfmpegMissing
            } else {
                ConvertError::Io(e.to_string())
            }
        })?;
    let stderr = child.stderr.take();
    match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait()).await {
        Err(_) => {
            child.kill().await.ok();
            child.wait().await.ok();
            Err(ConvertError::Timeout(timeout_secs))
        }
        Ok(Err(e)) => Err(ConvertError::Io(e.to_string())),
        Ok(Ok(status)) => {
            let mut err_buf = Vec::new();
            if let Some(mut s) = stderr {
                use tokio::io::AsyncReadExt;
                s.read_to_end(&mut err_buf).await.ok();
            }
            if status.success() {
                Ok(())
            } else {
                let tail = String::from_utf8_lossy(&err_buf);
                let tail: String = tail
                    .chars()
                    .rev()
                    .take(500)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                Err(ConvertError::Ffmpeg(tail))
            }
        }
    }
}

fn check_output(path: &Path) -> Result<(), ConvertError> {
    match std::fs::metadata(path) {
        Ok(m) if m.len() > 0 => Ok(()),
        _ => Err(ConvertError::EmptyOutput(path.display().to_string())),
    }
}

/// run_ffmpeg의 stdout 캡처 변형. framemd5 같은 리포트 출력을 읽을 때 쓴다.
async fn run_ffmpeg_capture(
    args: Vec<OsString>,
    timeout_secs: u64,
) -> Result<Vec<u8>, ConvertError> {
    let mut child = tokio::process::Command::new(ffmpeg_bin())
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                ConvertError::FfmpegMissing
            } else {
                ConvertError::Io(e.to_string())
            }
        })?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out = async {
        let mut buf = Vec::new();
        if let Some(mut s) = stdout {
            use tokio::io::AsyncReadExt;
            s.read_to_end(&mut buf).await.ok();
        }
        let status = child.wait().await?;
        Ok::<_, std::io::Error>((status, buf))
    };
    match tokio::time::timeout(Duration::from_secs(timeout_secs), out).await {
        Err(_) => {
            child.kill().await.ok();
            child.wait().await.ok();
            Err(ConvertError::Timeout(timeout_secs))
        }
        Ok(Err(e)) => Err(ConvertError::Io(e.to_string())),
        Ok(Ok((status, buf))) => {
            if status.success() {
                return Ok(buf);
            }
            let mut err_buf = Vec::new();
            if let Some(mut s) = stderr {
                use tokio::io::AsyncReadExt;
                s.read_to_end(&mut err_buf).await.ok();
            }
            let tail = String::from_utf8_lossy(&err_buf);
            let tail: String = tail
                .chars()
                .rev()
                .take(500)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            Err(ConvertError::Ffmpeg(tail))
        }
    }
}

/// framemd5 출력에서 전 프레임 해시가 같은지 본다. 한 줄도 없으면 false.
/// (frames_all_identical과 같은 판정. 스트림이 아니라 버퍼로 받는다.)
fn hashes_all_identical(out: &[u8]) -> bool {
    let text = String::from_utf8_lossy(out);
    let mut first: Option<&str> = None;
    let mut frames = 0usize;
    for line in text.lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let Some(hash) = line.rsplit(',').next().map(str::trim) else {
            continue;
        };
        frames += 1;
        match &first {
            None => first = Some(hash),
            Some(h) if h != &hash => return false,
            _ => {}
        }
    }
    frames >= 1
}

/// 긴 변 기준 축소 전용 스케일식. 상한보다 작으면 `min`이 원본 값을 돌려줘
/// 확대하지 않는다. `-2`는 짝수 유지를 위한 것이다.
pub fn scale_filter(max_side: u32) -> String {
    format!(
        "scale=w='if(gt(iw,ih),min({m},iw),-2)':h='if(gt(iw,ih),-2,min({m},ih))'",
        m = max_side
    )
}

/// fps 필터 조각. `None`이면 필터 없음(원본 타이밍 그대로)이다.
/// 원본 fps를 알면 그 이하로 캡해서 중복 프레임이 생기지 않게 한다.
pub fn fps_filter_part(cap: Option<u32>, src_fps: Option<f64>) -> Option<String> {
    let cap = cap?;
    let eff = match src_fps {
        Some(s) if s > 0.0 => (f64::from(cap).min(s).floor() as u32).max(1),
        _ => cap,
    };
    Some(format!("fps={eff}"))
}

fn palettegen_part(max_colors: u32) -> String {
    let mut s = "palettegen=reserve_transparent=1:stats_mode=diff".to_string();
    if max_colors != 256 {
        s.push_str(&format!(":max_colors={max_colors}"));
    }
    s
}

/// GIF 팔레트 체인. 색은 256개 유지(기본값), 용량은 차이 영역만 다시 그리는
/// diff_mode로 줄인다. fps 필터를 쓰지 않을 때 원본 프레임 수·타이밍을
/// 그대로 따른다 (fps 변환이 중복 프레임을 끼워 넣는 문제 방지).
pub fn gif_palette_vf(max_colors: u32) -> String {
    format!(
        "format=rgba,split[s0][s1];[s0]{gen}[p];[s1][p]paletteuse=alpha_threshold=128:dither=bayer:bayer_scale=3:diff_mode=rectangle",
        gen = palettegen_part(max_colors)
    )
}

/// GIF용 -vf 전체: `{fps?,}scale,palette` 순서. fps 필터는 분기 전에 걸어야
/// 팔레트와 프레임이 같은 타이밍을 본다.
pub fn gif_vf(opts: &ConvertOptions, src_fps: Option<f64>) -> String {
    let mut vf = String::new();
    if let Some(f) = fps_filter_part(opts.fps_cap, src_fps) {
        vf.push_str(&f);
        vf.push(',');
    }
    vf.push_str(&scale_filter(opts.max_side));
    vf.push(',');
    vf.push_str(&gif_palette_vf(opts.max_colors));
    vf
}

/// 영상 소스의 프레임레이트를 잰다. 모르면 `None`.
pub async fn probe_src_fps(path: &Path, timeout_secs: u64) -> Option<f64> {
    let out = tokio::process::Command::new("ffprobe")
        .args([
            OsString::from("-v"),
            OsString::from("error"),
            OsString::from("-select_streams"),
            OsString::from("v:0"),
            OsString::from("-show_entries"),
            OsString::from("stream=avg_frame_rate"),
            OsString::from("-of"),
            OsString::from("csv=p=0"),
            path.as_os_str().to_owned(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();
    let out = tokio::time::timeout(Duration::from_secs(timeout_secs), out)
        .await
        .ok()
        .and_then(|r| r.ok())?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let (num, den) = s.split_once('/')?;
    let (num, den): (f64, f64) = (num.parse().ok()?, den.parse().ok()?);
    if den <= 0.0 || num <= 0.0 {
        return None;
    }
    Some(num / den)
}

/// TGS 소스의 기준 프레임레이트(`fr`)를 읽는다. 렌더 fps 상한용.
pub fn tgs_source_fps(tgs_data: &[u8]) -> Option<f64> {
    use flate2::read::GzDecoder;
    use std::io::Read;
    let mut json = Vec::new();
    GzDecoder::new(tgs_data).read_to_end(&mut json).ok()?;
    let meta: serde_json::Value = serde_json::from_slice(&json).ok()?;
    meta.get("fr")?.as_f64().filter(|v| *v > 0.0)
}

pub async fn convert_static_webp_to_png(
    src: &Path,
    dst: &Path,
    opts: &ConvertOptions,
    timeout_secs: u64,
) -> Result<(), ConvertError> {
    let vf = format!("{},format=rgba", scale_filter(opts.max_side));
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
            dst.as_os_str().to_owned(),
        ],
        timeout_secs,
    )
    .await?;
    check_output(dst)
}

/// 움직임 GIF 변환과 움직임 판정을 한 번의 디코딩으로 끝낸다.
///
/// 한 ffmpeg 실행으로 GIF 파일·첫 프레임 PNG·framemd5(stdout)를 동시에 뽑는다.
/// 해시 쪽은 옵션 적용 전 원본 프레임 기준이라 fps 캡/해상도 영향을 받지 않는다
/// (판정 정확도는 기존 frames_all_identical과 같은 전 프레임 픽셀 해시 비교).
/// 움직이면 GIF를 쓰고 PNG를 버리고, 정적이면 GIF를 버리고 PNG를 쓴다.
/// PNG 1장 인코딩은 수십 ms라 무시할 수준이다.
///
/// `dst_stem`은 확장자 없는 기본 경로다. `video`는 webm 입력용 디코더 지정이다.
/// 반환: (실제 형식, 실제 출력 경로).
pub async fn convert_motion(
    src: &Path,
    dst_stem: &Path,
    opts: &ConvertOptions,
    timeout_secs: u64,
    video: bool,
) -> Result<(StickerFormat, PathBuf), ConvertError> {
    // fps 상한이 있을 때만 원본 fps를 잰다. 모르면 상한을 그대로 적용한다.
    let src_fps = if opts.fps_cap.is_some() {
        probe_src_fps(src, timeout_secs.min(20)).await
    } else {
        None
    };
    let dst_gif = dst_stem.with_extension("gif");
    let dst_png = dst_stem.with_extension("png");
    let mut args: Vec<OsString> = vec![OsString::from("-v"), OsString::from("error")];
    if video {
        args.push(OsString::from("-c:v"));
        args.push(OsString::from("libvpx-vp9"));
    }
    args.extend([
        OsString::from("-i"),
        src.as_os_str().to_owned(),
        // GIF 쪽: 옵션 적용 체인.
        OsString::from("-map"),
        OsString::from("0:v"),
        OsString::from("-vf"),
        OsString::from(gif_vf(opts, src_fps)),
        OsString::from("-loop"),
        OsString::from("0"),
        dst_gif.as_os_str().to_owned(),
        // PNG 쪽: 첫 프레임만. 정적 판정 때 쓴다.
        OsString::from("-map"),
        OsString::from("0:v"),
        OsString::from("-vf"),
        OsString::from(format!("{},format=rgba", scale_filter(opts.max_side))),
        OsString::from("-frames:v"),
        OsString::from("1"),
        dst_png.as_os_str().to_owned(),
        // 해시 쪽: 원본 프레임 기준. palettegen이 어차피 끝까지 디코딩하므로
        // 추가 디코딩 비용 없이 해시 계산만 얹힌다.
        OsString::from("-map"),
        OsString::from("0:v"),
        OsString::from("-vf"),
        OsString::from("format=rgba"),
        OsString::from("-f"),
        OsString::from("framemd5"),
        OsString::from("-"),
    ]);
    let hashes = run_ffmpeg_capture(args, timeout_secs).await?;
    // ffmpeg이 성공했는데 출력이 없으면 변환 실패다.
    check_output(&dst_gif)?;
    check_output(&dst_png)?;
    if hashes_all_identical(&hashes) {
        std::fs::remove_file(&dst_gif).ok();
        let fmt = if video {
            StickerFormat::StaticVideo
        } else {
            StickerFormat::StaticWebp
        };
        Ok((fmt, dst_png))
    } else {
        std::fs::remove_file(&dst_png).ok();
        let fmt = if video {
            StickerFormat::Webm
        } else {
            StickerFormat::AnimatedWebp
        };
        Ok((fmt, dst_gif))
    }
}

/// dotlottie-rs 소프트웨어 렌더러로 프레임을 PNG 시퀀스로 렌더링한다.
/// 반환: (프레임 수, 너비, 높이). 블로킹 작업이므로 호출자가 spawn_blocking 으로 감싼다.
pub fn render_tgs_frames(
    tgs_data: &[u8],
    frames_dir: &Path,
    fps: u32,
) -> Result<(u32, u32, u32), ConvertError> {
    use dotlottie_rs::{ColorSpace, Player};
    use flate2::read::GzDecoder;
    use std::io::Read;

    let mut json = Vec::new();
    GzDecoder::new(tgs_data)
        .read_to_end(&mut json)
        .map_err(|e| ConvertError::TgsParse(format!("gzip 해제 실패: {e}")))?;
    let meta: serde_json::Value = serde_json::from_slice(&json)
        .map_err(|e| ConvertError::TgsParse(format!("lottie JSON 파싱 실패: {e}")))?;
    let width = meta
        .get("w")
        .and_then(|v| v.as_u64())
        .unwrap_or(512)
        .clamp(1, 2048) as u32;
    let height = meta
        .get("h")
        .and_then(|v| v.as_u64())
        .unwrap_or(512)
        .clamp(1, 2048) as u32;
    let src_fps = meta
        .get("fr")
        .and_then(|v| v.as_f64())
        .filter(|v| *v > 0.0)
        .unwrap_or(60.0);
    let in_point = meta.get("ip").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let out_point = meta
        .get("op")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0)
        .max(in_point + 1.0);
    let total_src = (out_point - in_point).max(1.0);
    let duration_s = total_src / src_fps;
    let n_out = ((duration_s * f64::from(fps)).round() as u32).clamp(1, 600);

    let data =
        CString::new(json).map_err(|e| ConvertError::TgsParse(format!("NUL 바이트: {e}")))?;
    let mut player = Player::new();
    let mut buf = vec![0u32; (width as usize) * (height as usize)];
    // 주의: dotlottie-rs는 load보다 먼저 렌더 타깃을 잡아야 한다.
    player
        .set_sw_target(&mut buf, width, width, height, ColorSpace::ABGR8888)
        .map_err(|e| ConvertError::TgsRender(format!("렌더 타깃 설정 실패: {e:?}")))?;
    player
        .load_animation_data(&data)
        .map_err(|e| ConvertError::TgsParse(format!("애니메이션 로드 실패: {e:?}")))?;

    for i in 0..n_out {
        // 경계 프레임(0, 끝)은 렌더러가 거부하므로 내부를 균등 샘플링한다.
        let frame = in_point + total_src * f64::from(i + 1) / f64::from(n_out + 1);
        player
            .set_frame(frame as f32)
            .map_err(|e| ConvertError::TgsRender(format!("프레임 이동 실패({i}): {e:?}")))?;
        player
            .render()
            .map_err(|e| ConvertError::TgsRender(format!("렌더 실패({i}): {e:?}")))?;
        // u32 ABGR8888(LE 바이트 순서 RRGGBBAA) → RGBA 바이트
        let mut rgba = Vec::with_capacity(buf.len() * 4);
        for v in &buf {
            rgba.extend_from_slice(&[
                (v & 0xff) as u8,
                ((v >> 8) & 0xff) as u8,
                ((v >> 16) & 0xff) as u8,
                ((v >> 24) & 0xff) as u8,
            ]);
        }
        let frame_path = frames_dir.join(format!("frame{i:04}.png"));
        image::save_buffer(&frame_path, &rgba, width, height, image::ColorType::Rgba8)
            .map_err(|e| ConvertError::TgsRender(format!("PNG 저장 실패({i}): {e}")))?;
    }
    Ok((n_out, width, height))
}

pub async fn convert_tgs_to_gif(
    src: &Path,
    dst: &Path,
    opts: &ConvertOptions,
    render_fps: u32,
    timeout_secs: u64,
    work_dir: &Path,
) -> Result<(), ConvertError> {
    let tgs_data = tokio::fs::read(src).await.map_err(ConvertError::from)?;
    // TGS는 렌더 단계에서 프레임 수를 정한다. 상한이 있으면 소스 fr 이하로
    // 캡하고, 없으면 호출자가 준 render_fps(기본 tgs_fps)를 쓴다.
    // GIF 단계 fps 필터는 이미 맞는 속도라 붙이지 않는다.
    let render = match opts.fps_cap {
        Some(n) => match tgs_source_fps(&tgs_data) {
            Some(s) => (f64::from(n).min(s).floor() as u32).max(1),
            None => n,
        },
        None => render_fps,
    };
    let frames_dir: PathBuf = {
        let mut d = work_dir.to_path_buf();
        d.push(format!("tgsframes-{}", std::process::id()));
        std::fs::create_dir_all(&d)?;
        d
    };
    let frames_dir_owned = frames_dir.clone();
    tokio::task::spawn_blocking(move || render_tgs_frames(&tgs_data, &frames_dir_owned, render))
        .await
        .map_err(|e| ConvertError::TgsRender(format!("렌더 태스크 실패: {e}")))??;
    let pattern = frames_dir.join("frame%04d.png");
    let vf = format!(
        "{},{}",
        scale_filter(opts.max_side),
        gif_palette_vf(opts.max_colors)
    );
    run_ffmpeg(
        vec![
            OsString::from("-v"),
            OsString::from("error"),
            OsString::from("-framerate"),
            OsString::from(render.to_string()),
            OsString::from("-i"),
            pattern.as_os_str().to_owned(),
            OsString::from("-vf"),
            OsString::from(vf),
            OsString::from("-loop"),
            OsString::from("0"),
            dst.as_os_str().to_owned(),
        ],
        timeout_secs,
    )
    .await?;
    std::fs::remove_dir_all(&frames_dir).ok();
    check_output(dst)
}

/// 모든 프레임이 픽셀 단위로 같은지 framemd5 해시로 확인한다.
/// 정적 그림을 영상 스티커(webm)로 만든 팩을 PNG로 내보내기 위함.
async fn frames_all_identical(src: &Path, video: bool, timeout_secs: u64) -> bool {
    let mut args: Vec<OsString> = vec![OsString::from("-v"), OsString::from("error")];
    if video {
        args.push(OsString::from("-c:v"));
        args.push(OsString::from("libvpx-vp9"));
    }
    args.push(OsString::from("-i"));
    args.push(src.as_os_str().to_owned());
    args.push(OsString::from("-vf"));
    args.push(OsString::from("format=rgba"));
    args.push(OsString::from("-f"));
    args.push(OsString::from("framemd5"));
    args.push(OsString::from("-"));
    // 스트리밍으로 읽다가 다른 해시가 나오면 바로 종료한다.
    // 움직이는 스티커는 보통 두 번째 프레임에서 갈리므로 전체를 읽지 않는다.
    let mut child = match tokio::process::Command::new(ffmpeg_bin())
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return false,
    };
    let stdout = match child.stdout.take() {
        Some(s) => s,
        None => return false,
    };
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut lines = BufReader::new(stdout).lines();
    let scan = async {
        let mut first: Option<String> = None;
        let mut frames = 0usize;
        while let Ok(Some(line)) = lines.next_line().await {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let Some(hash) = line.rsplit(',').next().map(str::trim) else {
                continue;
            };
            frames += 1;
            match &first {
                None => first = Some(hash.to_string()),
                Some(h) if h != hash => return false,
                _ => {}
            }
        }
        frames >= 1
    };
    let result = tokio::time::timeout(Duration::from_secs(timeout_secs), scan).await;
    child.kill().await.ok();
    child.wait().await.ok();
    matches!(result, Ok(true))
}

/// webm/애니메이션 webp인데 움직임이 없으면 정적 형식으로 바꾼다.
pub async fn refine_format(src: &Path, fmt: StickerFormat, timeout_secs: u64) -> StickerFormat {
    match fmt {
        StickerFormat::Webm if frames_all_identical(src, true, timeout_secs).await => {
            StickerFormat::StaticVideo
        }
        StickerFormat::AnimatedWebp if frames_all_identical(src, false, timeout_secs).await => {
            StickerFormat::StaticWebp
        }
        other => other,
    }
}

pub async fn convert_static_video_to_png(
    src: &Path,
    dst: &Path,
    opts: &ConvertOptions,
    timeout_secs: u64,
) -> Result<(), ConvertError> {
    let vf = format!("{},format=rgba", scale_filter(opts.max_side));
    run_ffmpeg(
        vec![
            OsString::from("-v"),
            OsString::from("error"),
            OsString::from("-c:v"),
            OsString::from("libvpx-vp9"),
            OsString::from("-i"),
            src.as_os_str().to_owned(),
            OsString::from("-vf"),
            OsString::from(vf),
            OsString::from("-frames:v"),
            OsString::from("1"),
            dst.as_os_str().to_owned(),
        ],
        timeout_secs,
    )
    .await?;
    check_output(dst)
}

/// 변환 결과. 움직임 판정까지 끝난 뒤라 형식이 바뀔 수 있다
/// (정적 webm/애니메이션 webp → PNG).
pub struct ConvertOutcome {
    pub fmt: StickerFormat,
    pub path: PathBuf,
}

/// `dst_stem`은 확장자 없는 기본 경로다. 실제 확장자는 판정 뒤에 붙는다.
/// `render_fps`는 TGS 렌더용(그 외 형식은 무시).
pub async fn convert_file(
    src: &Path,
    dst_stem: &Path,
    fmt: StickerFormat,
    opts: &ConvertOptions,
    render_fps: u32,
    timeout_secs: u64,
    work_dir: &Path,
) -> Result<ConvertOutcome, ConvertError> {
    match fmt {
        StickerFormat::StaticWebp => {
            let dst = dst_stem.with_extension("png");
            convert_static_webp_to_png(src, &dst, opts, timeout_secs).await?;
            Ok(ConvertOutcome { fmt, path: dst })
        }
        StickerFormat::AnimatedWebp => {
            let (fmt, path) = convert_motion(src, dst_stem, opts, timeout_secs, false).await?;
            Ok(ConvertOutcome { fmt, path })
        }
        StickerFormat::Webm => {
            let (fmt, path) = convert_motion(src, dst_stem, opts, timeout_secs, true).await?;
            Ok(ConvertOutcome { fmt, path })
        }
        StickerFormat::StaticVideo => {
            let dst = dst_stem.with_extension("png");
            convert_static_video_to_png(src, &dst, opts, timeout_secs).await?;
            Ok(ConvertOutcome { fmt, path: dst })
        }
        StickerFormat::Tgs => {
            let dst = dst_stem.with_extension("gif");
            convert_tgs_to_gif(src, &dst, opts, render_fps, timeout_secs, work_dir).await?;
            Ok(ConvertOutcome { fmt, path: dst })
        }
    }
}

/// 시작 시 ffmpeg/ffprobe 존재와 최소 버전을 확인한다.
pub fn check_ffmpeg(min_major: u64) -> Result<String, String> {
    for bin in ["ffmpeg", "ffprobe"] {
        let out = std::process::Command::new(bin)
            .arg("-version")
            .output()
            .map_err(|_| format!("{bin} 을 찾을 수 없습니다. macOS: brew install ffmpeg"))?;
        if !out.status.success() {
            return Err(format!("{bin} 실행 실패"));
        }
    }
    let out = std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .unwrap();
    let first = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    let major = first
        .split_whitespace()
        .nth(2)
        .and_then(|v| v.split('.').next())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    if major < min_major {
        return Err(format!(
            "ffmpeg {major} 은(는) 너무 오래됐습니다(최소 {min_major} 필요): {first}"
        ));
    }
    Ok(first)
}

/// 테스트용: 바이트를 파일에 쓴다.
pub fn write_test_file(dir: &Path, name: &str, data: &[u8]) -> PathBuf {
    let p = dir.join(name);
    let mut f = std::fs::File::create(&p).unwrap();
    f.write_all(data).unwrap();
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data");
        std::fs::read(dir.join(name)).unwrap()
    }

    #[test]
    fn detect_static_webp() {
        assert_eq!(
            detect_format(&fixture("static.webp"), false, false),
            Some(StickerFormat::StaticWebp)
        );
    }

    #[test]
    fn detect_animated_webp() {
        let d = fixture("anim.webp");
        assert_eq!(
            detect_format(&d, false, false),
            Some(StickerFormat::AnimatedWebp)
        );
        assert_eq!(
            detect_format(&d, true, false),
            Some(StickerFormat::AnimatedWebp)
        );
    }

    #[test]
    fn detect_tgs_signature() {
        assert_eq!(
            detect_format(&fixture("sample.tgs"), false, false),
            Some(StickerFormat::Tgs)
        );
        assert_eq!(
            detect_format(&fixture("sample.tgs"), true, false),
            Some(StickerFormat::Tgs)
        );
    }

    #[test]
    fn scale_filter_caps_long_side_only() {
        assert_eq!(
            scale_filter(512),
            "scale=w='if(gt(iw,ih),min(512,iw),-2)':h='if(gt(iw,ih),-2,min(512,ih))'"
        );
        assert_eq!(
            scale_filter(256),
            "scale=w='if(gt(iw,ih),min(256,iw),-2)':h='if(gt(iw,ih),-2,min(256,ih))'"
        );
        // min이 원본 값을 돌려줘 상한보다 작으면 확대하지 않는다.
        assert!(scale_filter(384).contains("min(384,iw)"));
    }

    #[test]
    fn fps_filter_part_absent_or_capped() {
        // 원본이면 필터 없음.
        assert_eq!(fps_filter_part(None, Some(30.0)), None);
        assert_eq!(fps_filter_part(None, None), None);
        // 원본을 모르면 상한 그대로.
        assert_eq!(fps_filter_part(Some(24), None), Some("fps=24".into()));
        // 원본보다 높으면 원본 이하로 캡한다.
        assert_eq!(fps_filter_part(Some(24), Some(30.0)), Some("fps=24".into()));
        assert_eq!(fps_filter_part(Some(24), Some(7.5)), Some("fps=7".into()));
        assert_eq!(fps_filter_part(Some(15), Some(0.0)), Some("fps=15".into()));
    }

    #[test]
    fn palette_chain_max_colors() {
        let full = gif_palette_vf(256);
        assert!(full.contains("palettegen=reserve_transparent=1:stats_mode=diff[p]"));
        assert!(!full.contains("max_colors"));
        let small = gif_palette_vf(128);
        assert!(small.contains("max_colors=128"));
    }

    #[test]
    fn gif_vf_order_and_defaults() {
        // 기본값: fps 필터 없음, max_colors 없음.
        let d = gif_vf(&ConvertOptions::default(), Some(30.0));
        assert!(!d.contains("fps="));
        assert!(!d.contains("max_colors"));
        assert!(d.starts_with("scale="));
        // 옵션 조합: fps → scale → palette 순서.
        let o = ConvertOptions {
            max_side: 256,
            fps_cap: Some(15),
            max_colors: 128,
        };
        let v = gif_vf(&o, Some(30.0));
        let fi = v.find("fps=15").unwrap();
        let si = v.find("scale=").unwrap();
        let pi = v.find("palettegen=").unwrap();
        assert!(fi < si && si < pi);
        assert!(v.contains("max_colors=128"));
    }

    #[test]
    fn detect_broken_gzip_is_not_tgs() {
        assert_eq!(detect_format(b"\x1f\x8bNOTGZIP", false, false), None);
        assert_eq!(detect_format(b"hello world", false, false), None);
        assert_eq!(detect_format(b"", false, false), None);
    }

    #[test]
    fn detect_video_flag_fallback() {
        assert_eq!(
            detect_format(b"RIFFxxxxWEBP....", false, true),
            Some(StickerFormat::Webm)
        );
        assert_eq!(
            detect_format(&[0x1a, 0x45, 0xdf, 0xa3, 0], false, false),
            Some(StickerFormat::Webm)
        );
    }

    #[tokio::test]
    async fn static_webp_to_png_keeps_alpha_and_size() {
        let dir = tempfile::tempdir().unwrap();
        let src = write_test_file(dir.path(), "a.webp", &fixture("static.webp"));
        let dst = dir.path().join("a.png");
        convert_static_webp_to_png(&src, &dst, &ConvertOptions::default(), 60)
            .await
            .unwrap();
        let img = image::open(&dst).unwrap().to_rgba8();
        assert_eq!(img.dimensions(), (256, 128));
        assert!(img.pixels().any(|p| p[3] != 255));
    }

    /// lavfi로 webm 픽스처를 만든다. 무손실이라 픽셀 판정이 결정적이다.
    async fn lavfi_webm(dir: &Path, name: &str, vf: &str) -> PathBuf {
        let src = dir.join(name);
        tokio::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", vf])
            .args(["-c:v", "libvpx-vp9", "-lossless", "1"])
            .arg(&src)
            .status()
            .await
            .unwrap();
        src
    }

    fn gif_frame_count(path: &Path) -> usize {
        let file = std::io::BufReader::new(std::fs::File::open(path).unwrap());
        let dec = image::codecs::gif::GifDecoder::new(file).unwrap();
        use image::AnimationDecoder;
        dec.into_frames().count()
    }

    #[tokio::test]
    async fn motion_moving_webp_stays_gif() {
        let dir = tempfile::tempdir().unwrap();
        let src = write_test_file(dir.path(), "a.webp", &fixture("anim.webp"));
        let (fmt, path) = convert_motion(
            &src,
            &dir.path().join("out"),
            &ConvertOptions::default(),
            60,
            false,
        )
        .await
        .unwrap();
        assert_eq!(fmt, StickerFormat::AnimatedWebp);
        assert_eq!(path.extension().unwrap(), "gif");
        assert!(gif_frame_count(&path) >= 2);
        // 버려진 PNG가 남지 않는다.
        assert!(!dir.path().join("out.png").exists());
    }

    #[tokio::test]
    async fn motion_moving_webm_stays_gif() {
        let dir = tempfile::tempdir().unwrap();
        let src = lavfi_webm(
            dir.path(),
            "a.webm",
            "testsrc=size=128x128:rate=10:duration=1",
        )
        .await;
        assert_eq!(
            detect_format(&std::fs::read(&src).unwrap(), false, true),
            Some(StickerFormat::Webm)
        );
        let (fmt, path) = convert_motion(
            &src,
            &dir.path().join("out"),
            &ConvertOptions::default(),
            60,
            true,
        )
        .await
        .unwrap();
        assert_eq!(fmt, StickerFormat::Webm);
        assert_eq!(path.extension().unwrap(), "gif");
        assert!(gif_frame_count(&path) >= 2);
        assert!(!dir.path().join("out.png").exists());
    }

    #[tokio::test]
    async fn motion_static_webm_becomes_png() {
        let dir = tempfile::tempdir().unwrap();
        // 전 프레임 같은 단색 영상.
        let src = lavfi_webm(
            dir.path(),
            "still.webm",
            "color=c=red:size=128x128:rate=10:duration=1",
        )
        .await;
        let (fmt, path) = convert_motion(
            &src,
            &dir.path().join("out"),
            &ConvertOptions::default(),
            60,
            true,
        )
        .await
        .unwrap();
        assert_eq!(fmt, StickerFormat::StaticVideo);
        assert_eq!(path.extension().unwrap(), "png");
        assert!(image::open(&path).is_ok());
        // 버려진 GIF가 남지 않는다.
        assert!(!dir.path().join("out.gif").exists());
    }

    #[tokio::test]
    async fn motion_subtle_change_stays_gif() {
        let dir = tempfile::tempdir().unwrap();
        // 4x4 점 하나만 깜빡이는 미세 움직임. 전역 64x64 해시로는 놓칠 수 있는
        // 수준이지만 전 픽셀 해시 비교는 잡는다.
        let src = lavfi_webm(
            dir.path(),
            "blink.webm",
            "color=c=0x404040:size=128x128:rate=10:duration=1,geq=r='r(X,Y)+between(X,10,13)*between(Y,10,13)*eq(mod(N,10),5)*200':g='g(X,Y)':b='b(X,Y)'",
        )
        .await;
        let (fmt, path) = convert_motion(
            &src,
            &dir.path().join("out"),
            &ConvertOptions::default(),
            60,
            true,
        )
        .await
        .unwrap();
        assert_eq!(fmt, StickerFormat::Webm);
        assert_eq!(path.extension().unwrap(), "gif");
        assert!(!dir.path().join("out.png").exists());
    }

    #[tokio::test]
    async fn motion_still_webp_becomes_png() {
        // 움직이지 않는 webp 입력도 같은 경로로 PNG가 된다(디코더 플래그만 다름).
        let dir = tempfile::tempdir().unwrap();
        let src = write_test_file(dir.path(), "a.webp", &fixture("static.webp"));
        let (fmt, path) = convert_motion(
            &src,
            &dir.path().join("out"),
            &ConvertOptions::default(),
            60,
            false,
        )
        .await
        .unwrap();
        assert_eq!(fmt, StickerFormat::StaticWebp);
        assert_eq!(path.extension().unwrap(), "png");
        assert!(!dir.path().join("out.gif").exists());
    }

    #[test]
    fn tgs_renders_transparent_and_sized() {
        let dir = tempfile::tempdir().unwrap();
        let frames = dir.path().join("frames");
        std::fs::create_dir_all(&frames).unwrap();
        let (n, w, h) = render_tgs_frames(&fixture("sample.tgs"), &frames, 30).unwrap();
        assert_eq!((n, w, h), (30, 512, 512));
        let img = image::open(frames.join("frame0000.png"))
            .unwrap()
            .to_rgba8();
        assert_eq!(img.get_pixel(5, 5)[3], 0);
        assert!(img.pixels().any(|p| p[0] > 200 && p[3] > 200));
    }

    #[tokio::test]
    async fn tgs_to_gif_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let src = write_test_file(dir.path(), "a.tgs", &fixture("sample.tgs"));
        let dst = dir.path().join("a.gif");
        convert_tgs_to_gif(&src, &dst, &ConvertOptions::default(), 30, 120, dir.path())
            .await
            .unwrap();
        assert!(dst.metadata().unwrap().len() > 0);
    }
}
