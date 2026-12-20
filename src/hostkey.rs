//! SFTP 서버 지문(호스트 키) 확인: 처음 보는 서버는 사용자 확인 후 저장, 바뀌면 차단.
use crate::config::data_dir;
use base64::Engine;
use sha2::{Digest, Sha256};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn known_hosts_path() -> PathBuf {
    data_dir().join("known_hosts")
}

#[derive(Clone, Debug)]
pub struct ScannedKey {
    pub line: String, // known_hosts 형식 한 줄
    pub key_type: String,
    pub blob_b64: String,
    pub fingerprint: String,
}

pub enum HostKeyState {
    Trusted,
    Unknown(Vec<ScannedKey>),
    Changed,
}

fn keyscan_exe() -> PathBuf {
    let win = std::env::var_os("WINDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let p = win.join(r"System32\OpenSSH\ssh-keyscan.exe");
    if p.exists() { p } else { PathBuf::from("ssh-keyscan.exe") }
}

fn fingerprint(blob_b64: &str) -> String {
    let raw = base64::engine::general_purpose::STANDARD.decode(blob_b64).unwrap_or_default();
    let h = Sha256::digest(&raw);
    format!("SHA256:{}", base64::engine::general_purpose::STANDARD_NO_PAD.encode(h))
}

fn scan(host: &str, port: u16) -> Result<Vec<ScannedKey>, String> {
    let out = Command::new(keyscan_exe())
        .args(["-T", "8", "-t", "ed25519,ecdsa,rsa", "-p", &port.to_string(), host])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|_| "ssh-keyscan 을 실행할 수 없습니다. Windows 설정 > 선택적 기능에서 'OpenSSH 클라이언트'를 설치해 주세요.".to_string())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let keys: Vec<ScannedKey> = text
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let _h = it.next()?;
            let t = it.next()?.to_string();
            let b = it.next()?.to_string();
            Some(ScannedKey { line: l.trim().to_string(), key_type: t, fingerprint: fingerprint(&b), blob_b64: b })
        })
        .collect();
    if keys.is_empty() {
        Err(format!("{host}:{port} 에서 서버 지문을 가져오지 못했습니다. 주소와 SFTP(SSH) 포트를 확인해 주세요."))
    } else {
        Ok(keys)
    }
}

fn host_pattern(host: &str, port: u16) -> String {
    if port == 22 { host.to_string() } else { format!("[{host}]:{port}") }
}

/// 저장된 키 목록 중 이 서버의 (type, blob)
fn saved_for(host: &str, port: u16) -> Vec<(String, String)> {
    let pat = host_pattern(host, port);
    std::fs::read_to_string(known_hosts_path())
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let h = it.next()?;
            if !h.split(',').any(|x| x.eq_ignore_ascii_case(&pat)) {
                return None;
            }
            Some((it.next()?.to_string(), it.next()?.to_string()))
        })
        .collect()
}

pub fn check(host: &str, port: u16) -> Result<HostKeyState, String> {
    let scanned = scan(host, port)?;
    let saved = saved_for(host, port);
    if saved.is_empty() {
        return Ok(HostKeyState::Unknown(scanned));
    }
    let mut matched = false;
    for k in &scanned {
        for (t, b) in &saved {
            if *t == k.key_type {
                if *b == k.blob_b64 {
                    matched = true;
                } else {
                    return Ok(HostKeyState::Changed);
                }
            }
        }
    }
    if matched { Ok(HostKeyState::Trusted) } else { Ok(HostKeyState::Changed) }
}

pub fn trust(keys: &[ScannedKey]) -> Result<(), String> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(known_hosts_path())
        .map_err(|e| format!("known_hosts 저장 실패: {e}"))?;
    for k in keys {
        writeln!(f, "{}", k.line).map_err(|e| e.to_string())?;
    }
    Ok(())
}
