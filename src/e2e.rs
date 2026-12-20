//! 통합 테스트(수동 실행): rclone 설치 → 로컬 SFTP/WebDAV/FTP 서버 → 앱 코드로 마운트/쓰기/해제.
//! 실행: NC_E2E_DIR=<임시폴더> NASCONNECT_DATA_DIR=<같은 폴더> cargo test --release e2e -- --ignored --nocapture
use crate::config::{self, Profile, Protocol};
use crate::creds;
use crate::mount::{Manager, Status, rclone_exe};
use crate::setup;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Servers(Vec<Child>);
impl Drop for Servers {
    fn drop(&mut self) {
        for c in &mut self.0 {
            let _ = c.kill();
        }
    }
}

fn serve(kind: &str, dir: &PathBuf, port: u16) -> Child {
    Command::new(rclone_exe())
        .args(["serve", kind])
        .arg(dir)
        .args(["--addr", &format!("127.0.0.1:{port}"), "--user", "t", "--pass", "testpw"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000)
        .spawn()
        .expect("serve")
}

#[test]
#[ignore]
fn e2e_all_protocols() {
    let base = PathBuf::from(std::env::var("NC_E2E_DIR").expect("NC_E2E_DIR"));
    assert_eq!(config::data_dir(), base, "NASCONNECT_DATA_DIR must equal NC_E2E_DIR");

    println!("== rclone 설치 (앱의 install_rclone) ==");
    setup::install_rclone(&|m| println!("  {m}")).expect("install_rclone");
    println!("  버전: {:?}", setup::rclone_version());
    assert!(setup::winfsp_installed(), "WinFsp 필요");

    let served = base.join("served");
    let cases = [
        (Protocol::Sftp, "sftp", 2222u16),
        (Protocol::WebDav, "webdav", 8089),
        (Protocol::Ftp, "ftp", 2121),
    ];
    let mut servers = Servers(vec![]);
    for (_, kind, port) in &cases {
        let d = served.join(kind);
        std::fs::create_dir_all(&d).unwrap();
        servers.0.push(serve(kind, &d, *port));
    }
    std::thread::sleep(Duration::from_secs(4));

    let mgr = Manager::new();
    for (proto, kind, port) in cases {
        println!("\n== {} ==", proto.label());
        let mut p = Profile::default();
        p.name = format!("테스트 {kind}");
        p.protocol = proto;
        p.host = "127.0.0.1".into();
        p.port = port;
        p.user = "t".into();
        p.https = false;
        p.ftps = false;
        creds::set(&creds::pw_key(&p.id), "testpw").unwrap();
        mgr.sync_profiles(&[p.clone()]);
        mgr.connect(p.clone(), false);

        let t0 = Instant::now();
        let mut trusted = false;
        let drive = loop {
            let (st, d) = mgr.status_of(&p.id);
            match st {
                Status::Connected => break d.expect("drive"),
                Status::AwaitingTrust(keys) => {
                    println!("  지문 확인 요청: {keys:?}");
                    if !trusted {
                        trusted = true;
                        mgr.trust_and_connect(&p.id);
                    }
                }
                Status::Error(e) => panic!("{} 연결 실패: {e}\n로그:\n{}", proto.label(), mgr.log.lock().unwrap().join("\n")),
                _ => {}
            }
            assert!(t0.elapsed() < Duration::from_secs(60), "시간 초과: {:?}", mgr.status_of(&p.id).0);
            std::thread::sleep(Duration::from_millis(300));
        };
        println!("  연결됨 {drive}: ({:.1}s)", t0.elapsed().as_secs_f32());

        // 한글 파일명 쓰기/읽기
        let f = PathBuf::from(format!("{drive}:\\한글_테스트.txt"));
        std::fs::write(&f, "hello nas").expect("write via drive");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "hello nas");
        // 대용량: 쓰고 바로 해제 → 서버에 완전히 올라가야 함
        let big = PathBuf::from(format!("{drive}:\\big.bin"));
        let data = vec![7u8; 40 * 1024 * 1024];
        std::fs::write(&big, &data).expect("write big");
        let t1 = Instant::now();
        mgr.disconnect_blocking(&p.id);
        println!("  해제 완료 ({:.1}s, 업로드 대기 포함)", t1.elapsed().as_secs_f32());
        let sd = served.join(kind);
        let small = std::fs::read_to_string(sd.join("한글_테스트.txt")).expect("small on server");
        assert_eq!(small, "hello nas");
        let len = std::fs::metadata(sd.join("big.bin")).expect("big on server").len();
        assert_eq!(len, data.len() as u64, "대용량 파일이 서버에 완전히 올라가지 않음");
        assert!(!PathBuf::from(format!("{drive}:\\")).exists(), "해제 후 드라이브가 남아 있음");
        println!("  {} 통과: 쓰기/읽기/대용량 업로드 후 해제 OK", proto.label());
        creds::delete(&creds::pw_key(&p.id));
    }
    drop(servers);
}

#[test]
#[ignore]
fn e2e_sftp_changed_key_and_bad_password() {
    let base = PathBuf::from(std::env::var("NC_E2E_DIR").expect("NC_E2E_DIR"));
    assert_eq!(config::data_dir(), base);
    assert!(rclone_exe().exists(), "먼저 e2e_all_protocols 를 실행해 rclone 을 설치하세요");
    let dir = base.join("served").join("sftp");
    // rclone serve sftp 는 호스트 키를 캐시해 재사용하므로, 저장된 지문을 변조해 '서버 키가 바뀐 상황'을 만든다.
    let kh = crate::hostkey::known_hosts_path();
    let tampered: Vec<String> = std::fs::read_to_string(&kh)
        .expect("known_hosts (이전 테스트가 남긴 파일)")
        .lines()
        .map(|l| {
            let mut f: Vec<String> = l.split_whitespace().map(|x| x.to_string()).collect();
            let mut c: Vec<char> = f[2].chars().collect();
            c[30] = if c[30] == 'A' { 'B' } else { 'A' };
            f[2] = c.into_iter().collect();
            f.join(" ")
        })
        .collect();
    std::fs::write(&kh, tampered.join("\n") + "\n").unwrap();
    let _srv = Servers(vec![serve("sftp", &dir, 2222)]);
    std::thread::sleep(Duration::from_secs(3));
    let mgr = Manager::new();
    let mut p = Profile::default();
    p.protocol = Protocol::Sftp;
    p.host = "127.0.0.1".into();
    p.port = 2222;
    p.user = "t".into();
    creds::set(&creds::pw_key(&p.id), "testpw").unwrap();
    mgr.sync_profiles(&[p.clone()]);
    mgr.connect(p.clone(), false);
    let t0 = Instant::now();
    let st = loop {
        let (s, _) = mgr.status_of(&p.id);
        if matches!(s, Status::Error(_) | Status::Connected | Status::AwaitingTrust(_)) {
            break s;
        }
        assert!(t0.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(200));
    };
    println!("지문 변경 시 상태: {st:?}");
    match st {
        Status::Error(e) => assert!(e.contains("지문"), "{e}"),
        other => panic!("바뀐 지문을 막지 못함: {other:?}"),
    }
    creds::delete(&creds::pw_key(&p.id));

    // 잘못된 비밀번호 (새 known_hosts 로 신뢰 후)
    let _ = std::fs::remove_file(crate::hostkey::known_hosts_path());
    let mut p2 = Profile::default();
    p2.protocol = Protocol::Sftp;
    p2.host = "127.0.0.1".into();
    p2.port = 2222;
    p2.user = "t".into();
    creds::set(&creds::pw_key(&p2.id), "WRONG").unwrap();
    mgr.sync_profiles(&[p2.clone()]);
    mgr.connect(p2.clone(), false);
    let mut trusted = false;
    let t0 = Instant::now();
    let st = loop {
        let (s, _) = mgr.status_of(&p2.id);
        match s {
            Status::AwaitingTrust(_) if !trusted => {
                trusted = true;
                mgr.trust_and_connect(&p2.id);
            }
            Status::Error(_) | Status::Connected => break s,
            _ => {}
        }
        assert!(t0.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(200));
    };
    println!("잘못된 비밀번호 시 상태: {st:?}");
    match st {
        Status::Error(e) => assert!(e.contains("인증"), "{e}"),
        other => panic!("{other:?}"),
    }
    creds::delete(&creds::pw_key(&p2.id));
}

/// 표시 용량 설정이 실제 마운트된 드라이브의 총 용량에 반영되는지 (이미 설치된 rclone.exe 를 tools 에 복사해 사용)
#[test]
#[ignore]
fn e2e_disk_size_setting() {
    let base = PathBuf::from(std::env::var("NC_E2E_DIR").expect("NC_E2E_DIR"));
    assert_eq!(config::data_dir(), base);
    let src = PathBuf::from(std::env::var("NC_RCLONE_SRC").expect("NC_RCLONE_SRC = 기존 rclone.exe 경로"));
    std::fs::copy(&src, rclone_exe()).expect("copy rclone");
    let dir = base.join("served").join("ftp");
    std::fs::create_dir_all(&dir).unwrap();
    let _srv = Servers(vec![serve("ftp", &dir, 2121)]);
    std::thread::sleep(Duration::from_secs(3));
    let mgr = Manager::new();
    for (tb, expect_tb) in [(0.0f32, 1024.0f64), (2.0, 2.0)] {
        let mut p = Profile::default();
        p.protocol = Protocol::Ftp;
        p.host = "127.0.0.1".into();
        p.port = 2121;
        p.user = "t".into();
        p.ftps = false;
        p.disk_tb = tb;
        creds::set(&creds::pw_key(&p.id), "testpw").unwrap();
        mgr.sync_profiles(&[p.clone()]);
        mgr.connect(p.clone(), false);
        let t0 = Instant::now();
        let drive = loop {
            match mgr.status_of(&p.id) {
                (Status::Connected, Some(d)) => break d,
                (Status::Error(e), _) => panic!("{e}"),
                _ => {}
            }
            assert!(t0.elapsed() < Duration::from_secs(40));
            std::thread::sleep(Duration::from_millis(300));
        };
        let out = Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", &format!("[IO.DriveInfo]::new('{drive}').TotalSize / 1TB")])
            .creation_flags(0x0800_0000)
            .output()
            .unwrap();
        let got: f64 = String::from_utf8_lossy(&out.stdout).trim().replace(',', ".").parse().unwrap();
        println!("disk_tb={tb} -> 탐색기 총 용량 {got:.2} TB");
        assert!((got - expect_tb).abs() < 0.01, "expected {expect_tb} TB, got {got}");
        mgr.disconnect_blocking(&p.id);
        creds::delete(&creds::pw_key(&p.id));
    }
}
