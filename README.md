# packpeel

스티커 1장과 스티커 팩 전체를 PNG/GIF로 변환해 문서(`sendDocument`)로 돌려주는 개인용 텔레그램 봇.
롱폴링으로 동작하며, 변환은 전부 로컬에서 한다.

## 스택 및 선택 이유

| 항목 | 버전 | 이유 |
| --- | --- | --- |
| Rust | stable(빌드용) | 지시서 요구. 서버 실행에는 툴체인 불필요 |
| teloxide / teloxide-core | 0.17.0 / 0.13.0 (작성 시 crates.io 최신 안정) | 필요한 Bot API를 전부 노출한다: `getStickerSet`, `getFile`(+`download_file`), `sendDocument`, 인라인 버튼, `editMessageText`, `answerCallbackQuery`, `getCustomEmojiStickers`, `getWebhookInfo`/`deleteWebhook`, `/create`용 `uploadStickerFile`·`createNewStickerSet`·`addStickerToSet`. 포크·RC 미사용. `reqwest` 직접 호출은 외부 수집(`/create`)에만 쓴다 |
| tokio | 1.55 | `Semaphore`(다운로드 8/변환 CPU 코어 수 제한), `watch` 채널(취소), `process::Command`(ffmpeg 인자 배열 실행·타임아웃 kill) |
| zip 9 / flate2 1 | 9.10 / 1.1 | ZIP 분할 생성 / TGS gzip 해제 |
| dotlottie-rs | 0.1.62 | 아래 TGS 렌더러 참조 |
| image 0.25 | 0.25.10 | 프레임 PNG 저장, 테스트의 GIF 검증 |
| thiserror / tracing | 2.0 / 0.1 | 에러 타입 / 로그 |
| dotenvy | 0.15.7 | `.env` 로딩 |

TLS는 **rustls만** 쓴다(`teloxide`의 `default-features = false` + `features = ["rustls", "ctrlc_handler"]`).
OpenSSL(native-tls)에 링크하지 않으므로 Fedora에서도 TLS 추가 설치가 필요 없다.

### TGS 렌더러 선정 과정

1. **rlottie 바인딩(`rlottie` 0.5.4 / `lottieconv` 0.3.1)을 우선 검토.** 네이티브 C++는 컴파일됐으나 최종 링크에서 실패했다:
   `ld: library 'stdc++' not found`. 현행 Xcode/macOS는 `libc++`만 제공하고 `libstdc++`를 제거했는데,
   `rlottie-sys` 0.2.12 빌드 스크립트가 `-lstdc++`를 고정으로 걸기 때문이다. 스텁 라이브러리 꼼수로 우회는
   가능하지만 배포 바이너리의 정합성을 해치므로 채택하지 않았다.
2. **대안으로 `dotlottie-rs` 0.1.62를 선정.** LottieFiles 공식 유지보수 크레이트(작성 시 2026-12-15 갱신),
   기본 기능의 소프트웨어 렌더러(`tvg-cpu`)만으로 빌드되며 시스템 의존성이 없다.
   `Player::load_animation_data` → `set_sw_target(ABGR8888)` → 프레임별 `set_frame`+`render()`로 RGBA 프레임을
   뽑고, 이후는 ffmpeg 팔레트 체인으로 투명 GIF를 만든다.
3. **검증:** `tests/data/sample.tgs`(512×512, 60fps, 빨간 사각형 이동)로 `cargo test`에서 확인 —
   30fps GIF 출력, 512×512 유지, 모서리 픽셀 알파 0(투명 배경 유지).
4. 주의: dotlottie-rs는 프레임 `0`과 끝 프레임을 거부한다. 내부를 균등 샘플링(`(i+1)/(n+1)`)해서 회피한다.

프레임워크가 모든 Bot API 메서드를 노출하므로 **`reqwest` 직접 호출은 없다.**
`premium_animation`은 `teloxide_core::types::StickerKind::Regular { premium_animation }` 필드로 노출된다.

## 요구 사항

- Rust stable(빌드용), ffmpeg/ffprobe 5 이상.
- macOS: `brew install ffmpeg`
- Fedora Asahi Remix ARM64: `sudo dnf install ffmpeg-free`
- 확인: `ffmpeg -version | head -1`, `ffprobe -version | head -1`,
  `ffmpeg -decoders 2>/dev/null | grep -E 'libvpx|vp9'`.
  `libvpx-vp9` 디코더가 없으면 rpmfusion의 `ffmpeg`로 교체한다.
  시작 시 `check_ffmpeg`가 존재·버전을 검사하고 없거나 너무 오래되면 에러로 종료한다.
  `palettegen=reserve_transparent` 옵션은 ffmpeg 5 이상에서 사용한다.

## 설정

`.env` 또는 환경 변수. `.env`는 권한 600(`chmod 600 .env`), git에 넣지 않는다(`.gitignore` 포함).
토큰과 허용 목록은 사용자가 직접 `.env`에 넣는다. 채팅·코드에 적지 않는다.

| 변수 | 기본값 | 설명 |
| --- | --- | --- |
| `BOT_TOKEN` | (필수) | BotFather 토큰. 코드·로그·에러 메시지에 절대 남기지 않음 |
| `ALLOWED_USER_IDS` | (비어 있음 → 누구에게도 응답 안 함) | 쉼표/공백 구분 숫자 ID |
| `TGS_FPS` | 30 | TGS→GIF 프레임레이트 |
| `CONVERT_TIMEOUT` | 60 | 변환 1건 타임아웃(초). 초과 시 해당 항목만 실패 |
| `DOWNLOAD_CONCURRENCY` | 8 | 팩 다운로드 동시 수 |
| `CONVERT_CONCURRENCY` | CPU 코어 수 | 팩 변환 동시 수 |
| `ZIP_SPLIT_BYTES` | 47185920 (45MB) | 이 크기를 넘기 전에 다음 ZIP으로 나눔 |
| `MAX_FILE_BYTES` | 20971520 (20MB) | 다운로드 전 `file_size` 확인, 초과 시 거부 |
| `ALLOW_DELETE_WEBHOOK` | false | true일 때만(사용자 동의) 시작 시 웹훅 삭제 |

## 첫 실행 (사용자 ID 확인 절차)

1. `.env`에 `BOT_TOKEN`만 넣고 `ALLOWED_USER_IDS`는 비워 둔 채 실행한다.
2. 텔레그램에서 봇에 `/start`를 보낸다. 봇은 응답하지 않는다.
3. 서버 로그에서 `/start from unauthorized user id=...` 한 줄을 찾아 숫자를 확인한다.
4. 그 숫자를 `ALLOWED_USER_IDS`에 넣고 재시작한다.

## BotFather 설정

1. `@BotFather` → `/newbot` → 봇 사용자명은 `@packpeel_bot`으로 시도한다.
   이미 사용 중이면 프로젝트 이름은 packpeel로 유지하고 다른 사용자명을 쓴다.
   토큰을 `.env`의 `BOT_TOKEN`에 넣는다. 채팅·코드에 붙여넣지 않는다.
2. `/setcommands`로 `start`, `help`, `create` 등록.
   (`/create`의 팩 이름 접미사 `_by_<봇>`은 실행 시 `getMe`로 읽은 실제
   사용자명을 쓰므로, 사용자명이 바뀌면 재시작만 하면 된다.)
3. 비공개 사용이면 `/setjoingroups`를 Disable.

## 빌드·실행 (단일 바이너리 배포)

서버에 Rust 툴체인이 필요 없게, 빌드한 바이너리만 배치한다.

```sh
cargo build --release
sudo cp target/release/packpeel /usr/local/bin/packpeel
```

`.env`가 있는 디렉터리에서 실행한다(`BOT_TOKEN`·`ALLOWED_USER_IDS` 포함):

```sh
cd ~/packpeel
chmod 600 .env
/usr/local/bin/packpeel
```

### Fedora ARM64에서 다시 빌드하기

맥에서 빌드한 바이너리는 Fedora에서 실행되지 않는다. Fedora에서 직접 빌드한다:

```sh
sudo dnf install gcc gcc-c++ ffmpeg-free
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh   # 또는 sudo dnf install rust cargo
cargo build --release
sudo cp target/release/packpeel /usr/local/bin/packpeel
ffmpeg -decoders 2>/dev/null | grep -E 'libvpx|vp9'   # vp9 디코더 확인
```

## 배포 (맥 서버 기준)

`deploy/packpeel.plist`를 참고한다. `REPLACE_ME`를 사용자명으로 고친 뒤:

```sh
mkdir -p ~/packpeel
cp .env ~/packpeel/.env && chmod 600 ~/packpeel/.env
cp deploy/packpeel.plist ~/Library/LaunchAgents/packpeel.plist
launchctl load ~/Library/LaunchAgents/packpeel.plist
```

- 바이너리(`/usr/local/bin/packpeel`)와 `.env`(`~/packpeel/.env`, 권한 600)를 배치한다.
  plist는 토큰을 포함하지 않는다. `.env`는 `WorkingDirectory`(`~/packpeel`)에서 읽는다.
- `KeepAlive`로 비정상 종료 시 재시작한다. 자동 로그인이 설정돼 있어 LaunchAgent로 충분하고,
  LaunchDaemon은 만들지 않는다.
- 로그: `~/Library/Logs/packpeel.log`. 확인: `tail -f ~/Library/Logs/packpeel.log`.
- 로그에 토큰·다운로드 URL이 없는지 확인: `grep -E 'bot[0-9]+:|file/bot' ~/Library/Logs/packpeel.log`
  (나오면 안 된다. 모든 로그 라인은 토큰 마스킹 writer를 거친다.)
- 리눅스용 systemd 예시는 `deploy/packpeel.service`에 있다. `REPLACE_ME`를 고치고:

```sh
sudo cp deploy/packpeel.service /etc/systemd/system/packpeel.service
sudo systemctl daemon-reload
sudo systemctl enable --now packpeel.service
journalctl -u packpeel.service -f
```

## 사용법

- 스티커 1장 → PNG/GIF 문서 + 옵션 버튼(해상도 `512`/`384`/`256`, GIF는 프레임
  `원본`/`24`/`20`/`15`와 색 `256`/`128` 추가). 누르면 그 설정으로 재변환해서
  새 문서와 새 버튼을 보낸다. 상태는 메모리 보관(1시간 만료, 사용자당 20개),
  연타는 진행 중이면 무시한다. `set_name`이 있으면 같은 메시지에
  "팩 전체 ZIP 받기" 버튼도 함께 둔다.
  팩 이름이 길어 `p:<이름>`이 64바이트를 넘으면 버튼 대신 팩 링크 전송을 안내한다.
  (서버 쪽 토큰 매핑을 쓰지 않은 이유: 매핑은 재시작하면 증발해 옛 버튼이 죽는다.
  팩 이름을 콜백 데이터에 직접 넣으면 재시작 후에도 버튼이 살아남는다.)
- 팩 링크(`https://t.me/addstickers/<이름>`), `tg://addstickers?set=<이름>`, 팩 이름 단독 입력, 또는 버튼 클릭
  → 옵션 화면(해상도/프레임/색, 기본 256/원본/256, 시작하기) → 진행률 메시지
  (`변환 중 37/120`, 2초 간격, 내용 동일 시 에러 무시) + 취소 버튼 → ZIP(들) 전송.
  옵션은 팩 내 모든 항목에 적용된다(정적은 해상도만, 영상/TGS는 프레임·색까지).
- `.webp` / `.webm` / `.tgs` 문서 직접 전송도 변환한다.
- 커스텀 이모지가 든 메시지 → `getCustomEmojiStickers`로 최대 10개까지 변환한다.
- 프리미엄 스티커: `premium_animation`(별도 TGS 이펙트)이 있으면 GIF로 변환해 함께 보낸다.
  실패하면 버리지 않고 캡션에 "이펙트 제외"를 적는다.
- `/create <주소>`: 디시콘(`https://dccon.dcinside.com/#178070`, 숫자만도 가능),
  카카오(`https://e.kakao.com/t/<slug>`)를 모아 새 스티커 팩을 만든다.
  정적→512px PNG(초과 시 WebP), 움직임→WebM VP9(3초 초과는 최대 2배속까지
  속도-up, 그 이상은 앞 3초). 120개 초과면 팩을 나눈다(` (1/2)`).
  같은 주소를 다시 보내면 새 팩이 또 생긴다. 취소해도 만든 팩은 남는다.
  아카콘(arca.live)은 로그인 벽 때문에 안내만 한다.
  완료 메시지에 "개인용으로만 쓰세요"가 붙는다.
  내부는 파이프라인이다: 변환→업로드→생성/추가를 겹쳐 실행하고 구간별 순서
  버퍼가 원본 순서를 지킨다. 팩 생성은 순서대로 이어지는 성공 50개가 모이거나
  구간 전체 판정이 끝나면 나가고, 추가는 순차 호출만 한다(업로드는 4 병렬).
  진행률은 `변환 n/전체 · 업로드 n/전체 · 추가 n/업로드성공` 한 메시지로 2초
  간격 갱신하고, 429가 오면 `텔레그램 속도 제한으로 N초 대기 중…`을 붙인다.
- ZIP: `001.png` … 순서 번호, `manifest.txt`(팩 이름·제목·개수·성공/실패·항목별 이모지·원본·결과) 포함,
  파일명 `<팩이름>.zip` / 분할 시 `<팩이름>_part1.zip`. 45MB는 누적 크기로 미리 나눈다(멀티 볼륨 미사용).
  512px GIF는 한 장이 수 MB까지 커질 수 있어 영상·애니메이션 팩 분할은 흔한 경우로 취급한다.

## 보안·운영 메모

- 토큰은 로그에 절대 찍히지 않는다. 전 로그 라인이 마스킹 writer를 통과하며,
  `RequestError` Display에 URL이 섞여도 `file/bot***`로 가려진다.
- `ALLOWED_USER_IDS`가 비어 있으면 응답하지 않는다. 허용 목록 밖 사용자에게는 변환도, 응답도 하지 않는다
  (단 `/start`의 사용자 ID는 로그에만 남긴다).
- 팩 이름은 영문자·숫자·밑줄, 64자 이하만 받는다.
- 임시 파일은 작업별 `tempfile::TempDir`에 만들고 Drop 시 항상 정리한다. 캐시 기능은 없다
  (보관 기간을 정할 것도 없이 변환 즉시 삭제).
- 429는 `retry_after`만큼 대기 후 재시도, 그 외 네트워크 오류는 최대 3회. 같은 봇 중복 폴링(409)은
  `TerminatedByOtherGetUpdates`로 감지해 명확한 로그 후 종료한다(KeepAlive가 살리므로 무한 충돌을 막는다).
- 웹훅이 있으면 시작하지 않고 로그로 알린다. `ALLOW_DELETE_WEBHOOK=true`일 때만(사용자 동의) 삭제한다.

## 테스트

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

`tests/data/`의 고정 픽스처(`static.webp`, `anim.webp`, `sample.tgs`)로 변환을 검증한다.
`webm` 픽스처는 ffmpeg lavfi로 테스트 시 생성한다(인코더 존재 확인됨).

체크리스트 결과(2026-12-21, 이 맥):

- [x] 정적 스티커 → 투명 PNG (256×128, 알파 유지)
- [x] 영상 스티커(webm) → GIF
- [x] 애니메이션 스티커(tgs) → 30fps GIF (512×512, 투명 유지)
- [x] 팩 링크 3종 파싱, 64바이트 초과 버튼 안내 분기(단위 테스트)
- [x] ZIP 단일/분할 생성, manifest 포함(단위 테스트)
- [x] 없는 팩·잘못된 링크 입력 검증(단위 테스트)
- [x] 빈 허용 목록 → 아무도 사용 불가(단위 테스트)
- [x] 토큰/URL 로그 마스킹(단위 테스트)
- [x] `cargo test`, `cargo clippy -- -D warnings`, `cargo fmt --check` 통과
- [x] release 바이너리 실행(토큰 없이 설정 오류로 정상 종료)
- [ ] 실제 팩·대형 ZIP 분할·버튼·취소·409 등 실봇 연동: **미검증** (토큰 미설정으로 폴링 불가)
- [x] `/create` 주소 파싱·SSRF allowlist·팩 이름 규칙·120개 분할·제목 64자·keywords 상한(단위 테스트)
- [x] 외부 엔드포인트 실측(2026-12-21): 디시콘 package_detail(빈 `ci_t`로 200),
  카카오 `/api/items/<slug>` 200·`hero.title`·`contents.items[]`,
  animatedUrl 실측 webp, dcimg5 200
- [x] 실파일 변환 체인 검증(ffmpeg 실측): 디시콘 200×200 PNG→512×512 PNG 234KB,
  카카오 webp(24프레임·약 3.16초)→512×512 webm 2.97초·188KB·`setpts` 속도-up
- [ ] `/create` 실봇 검증(팩 생성·링크 추가·gif 움직임·120개 초과 분할·취소):
  **미검증** (토큰 미설정으로 폴링 불가)
- [ ] 영상 webm alpha: 이 맥 ffmpeg 9.0.1+libvpx-vp9는 yuva420p를 yuv420p로
  떨어뜨림을 실측. 불투명 webm도 규격(512px·3초·256KB)은 만족. 실봇 업로드 **미검증**

## 실봇 검증 절차 (설정 완료 후 순서대로 수행)

1. 정적 스티커 1장 → 투명 배경 PNG 문서가 돌아오는지.
2. 영상 스티커 1장 → 투명 배경 GIF 문서가 돌아오는지.
3. 애니메이션 스티커 1장 → GIF 문서가 돌아오는지.
4. 스티커의 "팩 전체 ZIP 받기" 버튼 → ZIP이 완성되는지.
5. 팩 이름이 길어 버튼이 안 나올 때 팩 링크 전송 안내가 오는지.
6. 팩 변환 중 취소 버튼 → "취소했습니다" 메시지와 임시 파일 정리 여부.
7. 허용 목록 밖 계정 → 변환도 응답도 없는지.
8. 결과를 위 체크리스트 형식으로 보고한다.
