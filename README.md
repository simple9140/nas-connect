# NASConnect

NAS를 Windows 드라이브로 마운트하고 해제하는 작은 GUI 도구입니다. (Rust + egui)

- 지원 프로토콜: **SMB**, **WebDAV**, **FTP(S)**, **SFTP**
- SMB는 Windows 기본 기능, WebDAV/FTP/SFTP는 [rclone](https://rclone.org) + [WinFsp](https://winfsp.dev)로 마운트합니다.
- 비밀번호는 Windows 자격 증명 관리자에 저장하며 `profiles.json`/로그에는 남기지 않습니다.
- SFTP 서버 지문은 처음 접속 때 확인 후 저장하고, 바뀌면 접속을 차단합니다.
- 트레이 상주, 연결 끊김 자동 재연결, 해제 시 미업로드 파일 대기, 캐시 관리(최대 10GB) 지원.
- Windows 10 이상.

## 사용
1. `NASConnect.exe` 실행. WebDAV/FTP/SFTP를 쓰려면 상단 `준비 상태`의 [rclone 설치], [WinFsp 설치] 버튼을 누릅니다. (SMB만 쓰면 불필요)
2. `+ 추가`로 프로필을 만들고 `연결`.

> 서명되지 않은 exe라서 처음 실행할 때 SmartScreen 경고가 뜰 수 있습니다. **추가 정보 → 실행**을 누르세요.

## 빌드
```
cargo build --release
```
결과물: `target/release/nasconnect.exe` (단일 exe, 아이콘 포함).

배포용은 `build-release.ps1`로 빌드합니다. exe에 이 PC의 사용자 폴더 경로가 남지 않게 하고, 남아 있으면 실패로 끝납니다.

## 연결 해제와 종료
WebDAV/FTP/SFTP는 저장한 파일을 PC에 먼저 두고 NAS로 올립니다. 해제하거나 종료하면 남은 업로드가 끝날 때까지 기다립니다.
[기다리지 않고 해제]를 누르거나 PC가 꺼져 업로드가 끊기면, 같은 설정으로 다시 연결할 때 이어서 올립니다. 그 전에는 캐시를 비우지 마세요.

## 데이터 위치
exe 옆에 `profiles.json`, `known_hosts`, `tools\`, `logs\` 가 생깁니다(쓰기 불가 시 `%APPDATA%\NASConnect`). 캐시는 `%LOCALAPPDATA%\NASConnect\cache`.
`profiles.json`을 읽지 못하면 알려 주고, 처음 저장할 때 원본을 `profiles.json.bak`으로 보관합니다.
환경 변수 `NASCONNECT_DATA_DIR`로 데이터 폴더를 바꿀 수 있습니다.

## 테스트
```
cargo test --release
# rclone 을 내려받아 로컬 SFTP/WebDAV/FTP 서버로 마운트까지 확인하는 통합 테스트 (수동)
cargo test --release e2e -- --ignored --nocapture   # NC_E2E_DIR, NASCONNECT_DATA_DIR 필요
```

## 라이선스

[MIT](LICENSE) © 2026 fox

exe에 들어간 외부 라이브러리와 글꼴의 라이선스는 [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt)에 있습니다. exe를 배포할 때 함께 올립니다.
