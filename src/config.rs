//! 프로필 저장/불러오기 (profiles.json) 와 데이터 폴더 위치 결정.
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Protocol {
    Smb,
    WebDav,
    Ftp,
    Sftp,
}

impl Protocol {
    pub const ALL: [Protocol; 4] = [Protocol::Smb, Protocol::WebDav, Protocol::Ftp, Protocol::Sftp];
    pub fn label(self) -> &'static str {
        match self {
            Protocol::Smb => "SMB",
            Protocol::WebDav => "WebDAV",
            Protocol::Ftp => "FTP",
            Protocol::Sftp => "SFTP",
        }
    }
    pub fn default_port(self) -> u16 {
        match self {
            Protocol::Smb => 445,
            Protocol::WebDav => 5006,
            Protocol::Ftp => 21,
            Protocol::Sftp => 22,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    pub user: String,
    /// SMB: 공유 이름 / 그 외: 시작 경로
    pub path: String,
    /// 'Z' 처럼 한 글자. 비어 있으면 자동 선택.
    pub drive: String,
    pub auto_connect: bool,
    pub cache_gb: u32,
    /// 탐색기에 표시할 전체 용량(TB). 0 = 자동(서버가 알려 주는 값, 없으면 rclone 기본 1PB)
    pub disk_tb: f32,
    // SFTP
    pub use_key: bool,
    pub key_file: String,
    // FTP
    pub ftps: bool,
    // WebDAV
    pub https: bool,
    pub skip_cert_check: bool,
}

impl Default for Profile {
    fn default() -> Self {
        Profile {
            id: new_id(),
            name: "새 NAS".into(),
            protocol: Protocol::Smb,
            host: String::new(),
            port: Protocol::Smb.default_port(),
            user: String::new(),
            path: String::new(),
            drive: String::new(),
            auto_connect: false,
            cache_gb: 10,
            disk_tb: 0.0,
            use_key: false,
            key_file: String::new(),
            ftps: true,
            https: true,
            skip_cert_check: false,
        }
    }
}

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub struct Config {
    pub profiles: Vec<Profile>,
    pub start_with_windows: bool,
}

/// 표시 용량 상한(TB)
pub const MAX_DISK_TB: f32 = 1000.0;

/// 캐시 크기 상한(GB)
pub const MAX_CACHE_GB: u32 = 10;

pub fn new_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("p{:x}", n)
}

/// 데이터 폴더: exe 옆. 쓰기 불가하면 %APPDATA%\NASConnect.
pub fn data_dir() -> PathBuf {
    // 테스트/휴대용 설치를 위한 재지정
    if let Some(d) = std::env::var_os("NASCONNECT_DATA_DIR") {
        let d = PathBuf::from(d);
        let _ = std::fs::create_dir_all(&d);
        return d;
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let probe = exe_dir.join(".nc_write_test");
    if std::fs::write(&probe, b"x").is_ok() {
        let _ = std::fs::remove_file(&probe);
        return exe_dir;
    }
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or(exe_dir);
    let d = base.join("NASConnect");
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn tools_dir() -> PathBuf {
    let d = data_dir().join("tools");
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn logs_dir() -> PathBuf {
    let d = data_dir().join("logs");
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn cache_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(data_dir);
    let d = base.join("NASConnect").join("cache");
    let _ = std::fs::create_dir_all(&d);
    d
}

fn config_path() -> PathBuf {
    data_dir().join("profiles.json")
}

pub fn load() -> Config {
    let mut cfg: Config = std::fs::read_to_string(config_path())
        .ok()
        .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default();
    // 예전 설정 파일에 상한을 넘는 값이 있어도 상한으로 맞춘다
    for p in &mut cfg.profiles {
        p.cache_gb = p.cache_gb.clamp(1, MAX_CACHE_GB);
        p.disk_tb = if p.disk_tb.is_finite() { p.disk_tb.clamp(0.0, MAX_DISK_TB) } else { 0.0 };
    }
    cfg
}

pub fn save(cfg: &Config) -> Result<(), String> {
    let s = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    std::fs::write(config_path(), s).map_err(|e| format!("profiles.json 저장 실패: {e}"))
}
