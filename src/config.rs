//! 프로필 저장/불러오기 (profiles.json) 와 데이터 폴더 위치 결정.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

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
    /// 목록에서 묶어 보여 줄 그룹 이름(예: 회사, 집). 비어 있으면 그룹 없음
    pub group: String,
    /// 자유 메모(여러 줄 가능)
    pub memo: String,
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
            group: String::new(),
            memo: String::new(),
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
    /// 접어 둔 그룹 이름
    pub collapsed_groups: Vec<String>,
}

impl Profile {
    /// 앞뒤 공백을 뺀 그룹 이름 (비어 있으면 그룹 없음)
    pub fn group_name(&self) -> &str {
        self.group.trim()
    }
}

/// 목록의 한 묶음: 그룹 없는 프로필(맨 위, group 이 빈 문자열) 다음에 그룹들이 처음 나온 순서대로 이어진다.
/// `idxs` 는 `profiles` 벡터의 인덱스(벡터 순서대로).
#[derive(Debug, PartialEq)]
pub struct Section {
    pub group: String,
    pub idxs: Vec<usize>,
}

/// 항상 첫 항목이 '그룹 없음'(비어 있을 수 있음)이고, 이어서 이름이 있는 그룹들이 나온다.
pub fn sections(profiles: &[Profile]) -> Vec<Section> {
    let mut out = vec![Section { group: String::new(), idxs: vec![] }];
    for (i, p) in profiles.iter().enumerate() {
        let g = p.group_name();
        if g.is_empty() {
            out[0].idxs.push(i);
        } else if let Some(sec) = out.iter_mut().skip(1).find(|s| s.group == g) {
            sec.idxs.push(i);
        } else {
            out.push(Section { group: g.to_string(), idxs: vec![i] });
        }
    }
    out
}

/// 이름이 있는 그룹들(처음 나온 순서)
pub fn group_names(profiles: &[Profile]) -> Vec<String> {
    sections(profiles).into_iter().skip(1).map(|s| s.group).collect()
}

/// 끌어서 놓을 때: `ins`는 원래 목록에서 '이 항목 앞에 끼워 넣기' 위치(0..=개수).
/// 항목을 먼저 뺀 뒤 넣으므로 아래로 옮길 때는 한 칸 보정한다.
pub fn drop_index(from: usize, ins: usize) -> usize {
    if ins > from { ins - 1 } else { ins }
}

/// 같은 그룹 안에서 프로필 순서를 바꾼다. `ins` 는 그 그룹 안의 삽입 위치(0..=그룹 크기).
/// 다른 그룹의 위치는 건드리지 않는다.
pub fn reorder_in_group(profiles: &mut [Profile], id: &str, ins: usize) {
    let Some(idx) = profiles.iter().position(|p| p.id == id) else { return };
    let g = profiles[idx].group_name().to_string();
    let slots: Vec<usize> = (0..profiles.len()).filter(|&i| profiles[i].group_name() == g).collect();
    let Some(pos) = slots.iter().position(|&i| i == idx) else { return };
    if ins > slots.len() {
        return;
    }
    let to = drop_index(pos, ins);
    if to == pos {
        return;
    }
    let mut ps: Vec<Profile> = slots.iter().map(|&i| profiles[i].clone()).collect();
    let item = ps.remove(pos);
    ps.insert(to, item);
    for (&slot, p) in slots.iter().zip(ps) {
        profiles[slot] = p;
    }
}

/// 그룹 하나를 통째로 옮긴다. `ins` 는 이름 있는 그룹들 사이의 삽입 위치(0..=그룹 수).
/// 결과는 화면 순서(그룹 없음 → 그룹들)대로 정리된다.
pub fn reorder_groups(profiles: &mut Vec<Profile>, group: &str, ins: usize) {
    let secs = sections(profiles);
    let mut named: Vec<&Section> = secs.iter().skip(1).collect();
    let Some(pos) = named.iter().position(|s| s.group == group) else { return };
    if ins > named.len() {
        return;
    }
    let to = drop_index(pos, ins);
    let item = named.remove(pos);
    named.insert(to, item);
    let mut out: Vec<Profile> = secs[0].idxs.iter().map(|&i| profiles[i].clone()).collect();
    for s in named {
        out.extend(s.idxs.iter().map(|&i| profiles[i].clone()));
    }
    *profiles = out;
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
    // 한 번 정하면 실행 중에는 바꾸지 않는다. 백신 등으로 쓰기 확인이 한 번 실패했을 때
    // 다른 폴더에서 빈 설정을 읽거나 엉뚱한 곳에 저장하는 일을 막는다.
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(pick_data_dir).clone()
}

fn pick_data_dir() -> PathBuf {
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

pub fn config_path() -> PathBuf {
    data_dir().join("profiles.json")
}

/// 저장 중에 꺼져도 기존 파일이 깨지지 않도록 임시 파일에 다 쓴 뒤 한 번에 교체한다.
fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let replace = || {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        drop(f);
        // OneDrive·백신이 파일을 잠깐 잡고 있을 수 있어 짧게 재시도
        let mut left = 10;
        loop {
            match std::fs::rename(&tmp, path) {
                Err(_) if left > 0 => {
                    left -= 1;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                r => return r,
            }
        }
    };
    let res = replace();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// 읽지 못한 설정 파일을 덮어쓰지 않도록 `profiles.json.bak`(있으면 `.bak2`, `.bak3`…)으로 옮긴다.
/// 원본이 없으면 None.
pub fn set_aside(path: &Path) -> Result<Option<PathBuf>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let candidate = |n: u32| {
        let mut name = path.as_os_str().to_owned();
        name.push(if n == 1 { ".bak".to_string() } else { format!(".bak{n}") });
        PathBuf::from(name)
    };
    let backup = (1..).map(candidate).find(|p| !p.exists()).unwrap();
    std::fs::rename(path, &backup)
        .map_err(|e| format!("기존 설정 파일을 보관할 수 없어 저장하지 않았습니다 ({}): {e}", path.display()))?;
    Ok(Some(backup))
}

/// 파일이 없으면 기본값. 있는데 읽지 못하면 오류(빈 설정으로 덮어쓰지 않도록 호출한 쪽에서 구분)
pub fn load() -> Result<Config, String> {
    load_from(&config_path())
}

fn load_from(path: &Path) -> Result<Config, String> {
    let mut cfg: Config = match std::fs::read_to_string(path) {
        Ok(s) => serde_json::from_str(s.trim_start_matches('\u{feff}'))
            .map_err(|e| format!("설정 파일 형식 오류 ({}): {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
        Err(e) => return Err(format!("설정 파일을 읽을 수 없습니다 ({}): {e}", path.display())),
    };
    // 예전 설정 파일에 상한을 넘는 값이 있어도 상한으로 맞춘다
    for p in &mut cfg.profiles {
        p.cache_gb = p.cache_gb.clamp(1, MAX_CACHE_GB);
        p.disk_tb = if p.disk_tb.is_finite() { p.disk_tb.clamp(0.0, MAX_DISK_TB) } else { 0.0 };
    }
    Ok(cfg)
}

pub fn save(cfg: &Config) -> Result<(), String> {
    let s = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    write_atomic(&config_path(), &s).map_err(|e| format!("profiles.json 저장 실패: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomic_replaces_and_keeps_original_on_failure() {
        let dir = std::env::temp_dir().join(format!("nasconnect-atomic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("profiles");
        write_atomic(&path, "처음").unwrap();
        write_atomic(&path, "다음").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "다음");
        // 다른 프로그램이 파일을 잡고 있어 교체하지 못하면 원본은 그대로, 임시 파일은 정리
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _lock = std::fs::OpenOptions::new().read(true).share_mode(1).open(&path).unwrap();
            assert!(write_atomic(&path, "실패").is_err());
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "다음");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_file_is_default_but_broken_file_is_error() {
        let dir = std::env::temp_dir().join(format!("nasconnect-load-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("profiles.json");
        assert!(load_from(&path).unwrap().profiles.is_empty());
        for broken in ["", "{\"profiles\": [", "\0\0\0\0"] {
            std::fs::write(&path, broken).unwrap();
            assert!(load_from(&path).is_err(), "{broken:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn prof(name: &str, group: &str) -> Profile {
        let mut p = Profile::default();
        p.id = name.to_string();
        p.name = name.to_string();
        p.group = group.to_string();
        p
    }
    fn names(v: &[Profile]) -> Vec<&str> {
        v.iter().map(|p| p.name.as_str()).collect()
    }

    #[test]
    fn sections_put_ungrouped_first_then_groups_in_first_seen_order() {
        let v = vec![prof("a", "회사"), prof("b", ""), prof("c", "집"), prof("d", " 회사 "), prof("e", "")];
        let s = sections(&v);
        assert_eq!(s.len(), 3);
        assert_eq!((s[0].group.as_str(), s[0].idxs.clone()), ("", vec![1, 4]));
        assert_eq!((s[1].group.as_str(), s[1].idxs.clone()), ("회사", vec![0, 3]), "앞뒤 공백은 같은 그룹");
        assert_eq!((s[2].group.as_str(), s[2].idxs.clone()), ("집", vec![2]));
        assert_eq!(group_names(&v), ["회사", "집"]);
        assert_eq!(sections(&[]).len(), 1, "프로필이 없어도 '그룹 없음' 칸 하나");
    }

    #[test]
    fn reorder_in_group_moves_only_inside_its_group() {
        let mut v = vec![prof("a", "회사"), prof("x", "집"), prof("b", "회사"), prof("c", "회사")];
        // 회사 그룹 [a,b,c] 에서 c 를 맨 앞(ins=0)으로
        reorder_in_group(&mut v, "c", 0);
        assert_eq!(names(&v), ["c", "x", "a", "b"], "집(x)의 자리는 그대로");
        // a 를 b 뒤(ins=3: 그룹 끝)로
        reorder_in_group(&mut v, "c", 3);
        assert_eq!(names(&v), ["a", "x", "b", "c"]);
        // 제자리/범위 밖은 변화 없음
        reorder_in_group(&mut v, "a", 0);
        reorder_in_group(&mut v, "a", 1);
        reorder_in_group(&mut v, "a", 99);
        reorder_in_group(&mut v, "없음", 0);
        assert_eq!(names(&v), ["a", "x", "b", "c"]);
    }

    #[test]
    fn reorder_groups_moves_whole_blocks() {
        let mut v = vec![prof("u", ""), prof("a", "회사"), prof("x", "집"), prof("b", "회사"), prof("y", "집")];
        // 집(위치 1)을 맨 앞(ins=0)으로
        reorder_groups(&mut v, "집", 0);
        assert_eq!(names(&v), ["u", "x", "y", "a", "b"]);
        // 집을 맨 끝(ins=2)으로 -> 다시 회사, 집
        reorder_groups(&mut v, "집", 2);
        assert_eq!(names(&v), ["u", "a", "b", "x", "y"]);
        // 없는 그룹/범위 밖은 변화 없음
        reorder_groups(&mut v, "없음", 0);
        reorder_groups(&mut v, "집", 9);
        assert_eq!(names(&v), ["u", "a", "b", "x", "y"]);
    }

    #[test]
    fn old_profiles_json_without_group_loads() {
        let c: Config = serde_json::from_str(r#"{"profiles":[{"id":"p1","name":"옛날"}],"start_with_windows":false}"#).unwrap();
        assert_eq!(c.profiles[0].group, "");
        assert_eq!(c.profiles[0].memo, "");
        assert!(c.collapsed_groups.is_empty());
    }
}
