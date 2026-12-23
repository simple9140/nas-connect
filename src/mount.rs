//! 마운트 엔진: SMB 는 Windows 네이티브(WNet), WebDAV/FTP/SFTP 는 rclone mount (WinFsp).
use crate::cache;
use crate::config::{self, Profile, Protocol};
use crate::creds;
use crate::hostkey::{self, HostKeyState, ScannedKey};
use std::collections::HashMap;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::NO_ERROR;
use windows::Win32::NetworkManagement::WNet::{
    NETRESOURCEW, NET_CONNECT_FLAGS, RESOURCETYPE_DISK, WNetAddConnection2W, WNetCancelConnection2W,
};
use windows::Win32::Storage::FileSystem::GetLogicalDrives;
use windows::core::{PCWSTR, PWSTR};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_RETRIES: u8 = 3;
const RETRY_INTERVAL: Duration = Duration::from_secs(30);
/// 자동 연결 전에 NAS 가 응답할 때까지 기다리는 최대 시간(부팅 직후 네트워크가 늦게 올라오는 경우)
const NET_WAIT_SECS: u32 = 120;
const NET_POLL: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Idle,
    Connecting,
    /// 자동 연결 전 NAS(네트워크) 응답을 기다리는 중 (남은 초)
    WaitingNetwork(u32),
    Connected,
    Retrying(u8),
    Error(String),
    /// 서버가 응답하지 않아 연결하지 않음(오류가 아님: 다른 장소에 있는 NAS 등)
    Unreachable,
    /// 해제 중: 대기 중인 업로드가 끝나길 기다리는 중 (남은 개수)
    Closing(usize),
    /// SFTP 서버 지문을 사용자가 확인해야 함
    AwaitingTrust(Vec<(String, String)>), // (유형, 지문)
}

impl Status {
    /// 연결을 새로 시작하거나 설정/캐시를 만져도 되는 상태
    pub fn is_free(&self) -> bool {
        matches!(self, Status::Idle | Status::Error(_) | Status::Unreachable)
    }
}

pub struct MountInfo {
    pub profile: Profile,
    pub status: Status,
    pub drive: Option<char>,
    child: Option<Child>,
    rc: Option<(u16, String)>,
    want: bool,
    /// 연결/해제할 때마다 바뀌는 번호. 이전 시도의 작업 스레드가 새 상태를 건드리지 못하게 한다.
    attempt: u64,
    /// 같은 프로필의 마운트 작업과 캐시 삭제가 겹치지 않게 하는 잠금 (`mounts` 를 잠근 채로 잡지 말 것)
    op: Arc<Mutex<()>>,
    /// 해제할 때 업로드(또는 열린 파일)를 기다리지 않는다
    force: bool,
    /// SMB 응답 확인이 연속으로 실패한 횟수
    smb_fails: u8,
    /// 연결 시도 중 미리 잡아 둔 드라이브 문자(동시에 연결할 때 같은 문자를 고르지 않도록)
    reserved: Option<char>,
    next_retry: Option<Instant>,
    retries: u8,
    pending_keys: Vec<ScannedKey>,
    last_smb_check: Instant,
}

impl MountInfo {
    fn new(p: Profile) -> Self {
        MountInfo {
            profile: p,
            status: Status::Idle,
            drive: None,
            child: None,
            rc: None,
            want: false,
            attempt: 0,
            op: Arc::default(),
            force: false,
            smb_fails: 0,
            reserved: None,
            next_retry: None,
            retries: 0,
            pending_keys: vec![],
            last_smb_check: Instant::now(),
        }
    }
}

#[derive(Default)]
pub struct Manager {
    pub mounts: Mutex<HashMap<String, MountInfo>>,
    pub log: Mutex<Vec<String>>,
    /// 화면에 창으로 알려야 하는 내용
    alerts: Mutex<Vec<String>>,
    /// 열린 파일이 있어 해제하지 못한 SMB 프로필 (사용자에게 강제로 끊을지 묻는다)
    busy_smb: Mutex<Vec<String>>,
    next_attempt: AtomicU64,
    quitting: AtomicBool,
}

// ---------------------------------------------------------------- 로그
fn now_stamp() -> String {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    let t = unsafe { GetLocalTime() };
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

impl Manager {
    pub fn new() -> Arc<Self> {
        Arc::new(Manager::default())
    }

    pub fn log(&self, msg: impl AsRef<str>) {
        let line = format!("[{}] {}", now_stamp(), msg.as_ref());
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(config::logs_dir().join("NASConnect.log")) {
            let _ = writeln!(f, "{line}");
        }
        let mut l = self.log.lock().unwrap();
        l.push(line);
        let n = l.len();
        if n > 500 {
            l.drain(0..n - 500);
        }
    }

    /// 프로필 목록과 동기화 (저장 시 호출). 연결 중인 항목의 프로필은 건드리지 않는다.
    pub fn sync_profiles(&self, profiles: &[Profile]) {
        let mut m = self.mounts.lock().unwrap();
        for p in profiles {
            m.entry(p.id.clone()).and_modify(|i| {
                if !i.want && i.status.is_free() {
                    i.profile = p.clone();
                }
            }).or_insert_with(|| MountInfo::new(p.clone()));
        }
        let ids: Vec<String> = profiles.iter().map(|p| p.id.clone()).collect();
        m.retain(|k, v| ids.contains(k) || v.want || !v.status.is_free());
    }

    pub fn status_of(&self, id: &str) -> (Status, Option<char>) {
        self.mounts.lock().unwrap().get(id).map(|m| (m.status.clone(), m.drive)).unwrap_or((Status::Idle, None))
    }

    /// 전체 요약: 0=없음, 1=연결됨, 2=재시도/연결중, 3=오류
    pub fn overall(&self) -> u8 {
        let m = self.mounts.lock().unwrap();
        let mut r = 0;
        for i in m.values() {
            let s = match i.status {
                Status::Connected => 1,
                Status::Connecting | Status::WaitingNetwork(_) | Status::Retrying(_) | Status::AwaitingTrust(_) | Status::Closing(_) => 2,
                Status::Error(_) => 3,
                Status::Idle | Status::Unreachable => 0,
            };
            r = r.max(s);
        }
        r
    }

    fn set_status(&self, id: &str, s: Status) {
        if let Some(i) = self.mounts.lock().unwrap().get_mut(id) {
            i.status = s;
        }
    }

    fn new_attempt(&self) -> u64 {
        self.next_attempt.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn alert(&self, msg: String) {
        self.alerts.lock().unwrap().push(msg);
    }

    pub fn take_alerts(&self) -> Vec<String> {
        std::mem::take(&mut *self.alerts.lock().unwrap())
    }

    /// 열린 파일 때문에 해제하지 못한 SMB 프로필 id
    pub fn busy_smb(&self) -> Option<String> {
        self.busy_smb.lock().unwrap().first().cloned()
    }

    pub fn dismiss_busy_smb(&self, id: &str) {
        self.busy_smb.lock().unwrap().retain(|x| x != id);
    }

    /// 프로필의 작업 잠금. 프로필을 목록에서 지운 뒤에도 진행 중이던 작업이 끝나길 기다릴 때 쓴다.
    pub fn op_lock(&self, id: &str) -> Option<Arc<Mutex<()>>> {
        self.mounts.lock().unwrap().get(id).map(|i| i.op.clone())
    }

    /// 마운트되지 않은 프로필의 캐시를 다루는 동안 새 연결이 시작되지 않게 하고 `f` 를 실행한다. 사용 중이면 None.
    pub fn with_unmounted<T>(&self, id: &str, f: impl FnOnce() -> T) -> Option<T> {
        let op = self.op_lock(id);
        let _guard = op.as_ref().map(|o| o.lock().unwrap_or_else(|e| e.into_inner()));
        if !self.status_of(id).0.is_free() {
            return None;
        }
        Some(f())
    }

    // ------------------------------------------------------------ 연결
    /// auto=true 이면 첫 실패도 재시도 경로를 탄다(로그인 직후 네트워크가 아직 안 올라온 경우 대비)
    pub fn connect(self: &Arc<Self>, profile: Profile, auto: bool) {
        if self.is_quitting() {
            return;
        }
        let attempt;
        {
            let mut m = self.mounts.lock().unwrap();
            let e = m.entry(profile.id.clone()).or_insert_with(|| MountInfo::new(profile.clone()));
            if matches!(e.status, Status::Connecting | Status::WaitingNetwork(_) | Status::Connected | Status::Closing(_)) {
                return;
            }
            e.profile = profile.clone();
            e.want = true;
            e.force = false;
            e.retries = 0;
            e.next_retry = None;
            attempt = self.new_attempt();
            e.attempt = attempt;
            e.status = if auto { Status::WaitingNetwork(NET_WAIT_SECS) } else { Status::Connecting };
        }
        let me = self.clone();
        std::thread::spawn(move || me.connect_worker(profile, attempt, auto, auto));
    }

    /// 서버가 응답하는지 먼저 확인(최대 2초)하고, 응답이 있을 때만 연결한다.
    /// 응답이 없으면 오류로 만들지 않고 '응답 없음 - 건너뜀' 상태로 둔다. ([모두 연결]/[그룹 연결]용)
    pub fn connect_checked(self: &Arc<Self>, profile: Profile) {
        if self.is_quitting() {
            return;
        }
        let attempt;
        {
            let mut m = self.mounts.lock().unwrap();
            let e = m.entry(profile.id.clone()).or_insert_with(|| MountInfo::new(profile.clone()));
            if matches!(e.status, Status::Connecting | Status::WaitingNetwork(_) | Status::Connected | Status::Closing(_)) {
                return;
            }
            e.profile = profile.clone();
            e.want = true;
            e.force = false;
            e.retries = 0;
            e.next_retry = None;
            attempt = self.new_attempt();
            e.attempt = attempt;
            e.status = Status::Connecting;
        }
        let me = self.clone();
        std::thread::spawn(move || {
            if !profile.host.trim().is_empty() && !host_reachable(&profile) {
                me.log(format!("[{}] 서버가 응답하지 않아 건너뜁니다.", profile.name));
                me.update(&profile.id, attempt, |i| {
                    i.want = false;
                    i.status = Status::Unreachable;
                });
                return;
            }
            me.connect_worker(profile, attempt, false, false);
        });
    }

    /// 이 시도가 아직 유효할 때만(그 뒤에 해제/재연결/삭제되지 않았을 때만) 상태를 바꾼다. 바꿨으면 true.
    fn update(&self, id: &str, attempt: u64, f: impl FnOnce(&mut MountInfo)) -> bool {
        match self.mounts.lock().unwrap().get_mut(id) {
            Some(i) if i.want && i.attempt == attempt => {
                f(i);
                true
            }
            _ => false,
        }
    }

    /// `wait_net`: 시작할 때 자동 연결이면 먼저 NAS 가 응답할 때까지 기다린다
    fn connect_worker(self: &Arc<Self>, p: Profile, attempt: u64, is_retry: bool, wait_net: bool) {
        if wait_net && !self.wait_for_network(&p, attempt) {
            return; // 사용자가 해제했거나, 서버가 응답하지 않아 연결하지 않음
        }
        let Some(op) = self.mounts.lock().unwrap().get(&p.id).map(|i| i.op.clone()) else { return };
        // 취소된 이전 시도가 드라이브를 정리하거나 캐시를 지우는 중이면 끝날 때까지 기다린다
        let guard = op.lock().unwrap_or_else(|e| e.into_inner());
        if !self.is_current(&p.id, attempt) {
            return;
        }
        self.log(format!("[{}] 연결 시도 ({})", p.name, p.protocol.label()));
        let result = self.do_connect(&p, attempt);
        if let Some(i) = self.mounts.lock().unwrap().get_mut(&p.id) {
            i.reserved = None;
        }
        match result {
            Ok(Some((drive, child, rc))) => {
                let mut child = child;
                let rc_for_cache = rc.clone();
                let ok = self.update(&p.id, attempt, |i| {
                    i.status = Status::Connected;
                    i.drive = Some(drive);
                    i.child = child.take();
                    i.rc = rc;
                    i.retries = 0;
                    i.smb_fails = 0;
                    i.last_smb_check = Instant::now();
                });
                if ok {
                    self.log(format!("[{}] 연결됨 → {}:", p.name, drive));
                    drop(guard);
                    if let Some((port, pass)) = rc_for_cache {
                        self.tidy_old_cache(&p, port, &pass);
                    }
                } else {
                    // 연결 중에 해제/재연결/삭제됨: 방금 만든 드라이브를 되돌린다
                    if let Some(mut c) = child {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                    if p.protocol == Protocol::Smb {
                        let _ = smb_disconnect(drive, true);
                    }
                }
            }
            Ok(None) => {} // 사용자 확인 대기 상태로 전환됨(또는 취소됨)
            Err(e) => {
                let shown = self.update(&p.id, attempt, |i| {
                    if is_retry && i.retries < MAX_RETRIES {
                        i.retries += 1;
                        i.status = Status::Retrying(i.retries);
                        i.next_retry = Some(Instant::now() + RETRY_INTERVAL);
                    } else {
                        i.status = Status::Error(e.clone());
                        i.want = false;
                    }
                });
                if shown {
                    self.log(format!("[{}] 연결 실패: {}", p.name, e));
                }
            }
        }
    }

    /// 지금 쓰는 캐시 폴더가 아닌 예전 폴더를 정리한다. 모두 올라간 것이 확실할 때만 지우고, 아니면 알린다.
    /// (rclone 은 접속 설정이 바뀌면 캐시 폴더를 새로 만들고 예전 것은 다시 쓰지 않는다)
    fn tidy_old_cache(&self, p: &Profile, port: u16, pass: &str) {
        let Some(current) = rc_cache_folder(port, pass) else { return };
        let left = cache::remove_uploaded_except(&p.id, &current);
        if left > 0 {
            self.log(format!("[{}] 예전 캐시에 올라가지 않은 파일이 있을 수 있는 폴더 {left}개를 남겨 두었습니다.", p.name));
            self.alert(format!(
                "'{}' 프로필의 예전 접속 설정으로 저장하다가 NAS로 올라가지 않은 파일이 이 PC에 남아 있을 수 있습니다.\n[캐시 관리]의 [폴더 열기]에서 확인하고, 필요한 파일은 직접 NAS로 복사해 주세요.",
                p.name
            ));
        }
    }

    /// NAS 가 응답할 때까지 최대 NET_WAIT_SECS 초 기다린다. 이미 응답하면 바로 돌아온다.
    /// 기다리는 중 사용자가 해제하거나, 시간이 지나도 응답이 없으면 false(응답 없음 상태로 멈춤).
    fn wait_for_network(&self, p: &Profile, attempt: u64) -> bool {
        self.wait_for_network_secs(p, attempt, NET_WAIT_SECS)
    }

    fn wait_for_network_secs(&self, p: &Profile, attempt: u64, secs: u32) -> bool {
        if p.host.trim().is_empty() {
            return self.update(&p.id, attempt, |i| i.status = Status::Connecting);
        }
        let deadline = Instant::now() + Duration::from_secs(secs as u64);
        let mut logged = false;
        loop {
            if !self.is_current(&p.id, attempt) {
                return false;
            }
            if host_reachable(p) {
                if logged {
                    self.log(format!("[{}] 네트워크 응답 확인, 연결합니다.", p.name));
                }
                return self.update(&p.id, attempt, |i| i.status = Status::Connecting);
            }
            let left = deadline.saturating_duration_since(Instant::now()).as_secs() as u32;
            if left == 0 {
                // 오류로 만들지 않는다: 집/회사처럼 장소에 따라 접속이 안 되는 NAS 일 수 있다
                self.log(format!("[{}] {}초 동안 서버 응답이 없어 연결하지 않습니다.", p.name, secs));
                self.update(&p.id, attempt, |i| {
                    i.want = false;
                    i.status = Status::Unreachable;
                });
                return false;
            }
            if !logged {
                self.log(format!("[{}] NAS 응답을 기다리는 중 (최대 {}초)", p.name, NET_WAIT_SECS));
                logged = true;
            }
            self.update(&p.id, attempt, |i| i.status = Status::WaitingNetwork(left));
            std::thread::sleep(NET_POLL);
        }
    }

    fn is_current(&self, id: &str, attempt: u64) -> bool {
        self.mounts.lock().unwrap().get(id).is_some_and(|i| i.want && i.attempt == attempt)
    }

    /// Ok(Some) 연결됨, Ok(None) 사용자 확인 대기, Err 실패
    fn do_connect(self: &Arc<Self>, p: &Profile, attempt: u64) -> Result<Option<(char, Option<Child>, Option<(u16, String)>)>, String> {
        if p.host.trim().is_empty() {
            return Err("호스트(주소)를 입력해 주세요.".into());
        }
        let drive = self.pick_drive(p)?;
        match p.protocol {
            Protocol::Smb => {
                smb_connect(p, drive)?;
                Ok(Some((drive, None, None)))
            }
            _ => {
                if p.protocol == Protocol::Sftp {
                    match hostkey::check(p.host.trim(), p.port)? {
                        HostKeyState::Trusted => {}
                        HostKeyState::Changed => {
                            return Err("서버 지문이 이전에 저장된 값과 다릅니다. 중간자 공격이거나 서버가 재설치되었을 수 있어 접속을 차단했습니다.\n서버가 바뀐 것이 맞다면 exe 옆 known_hosts 파일에서 해당 서버 줄을 지운 뒤 다시 연결해 주세요.".into());
                        }
                        HostKeyState::Unknown(keys) => {
                            let shown = keys.iter().map(|k| (k.key_type.clone(), k.fingerprint.clone())).collect();
                            self.update(&p.id, attempt, |i| {
                                i.pending_keys = keys;
                                i.status = Status::AwaitingTrust(shown);
                            });
                            return Ok(None);
                        }
                    }
                }
                let (child, rc) = self.start_rclone(p, drive, attempt)?;
                Ok(Some((drive, Some(child), Some(rc))))
            }
        }
    }

    /// 사용자가 서버 지문을 신뢰함 → 저장 후 이어서 연결
    pub fn trust_and_connect(self: &Arc<Self>, id: &str) {
        let (keys, profile, attempt) = {
            let mut m = self.mounts.lock().unwrap();
            let Some(i) = m.get_mut(id) else { return };
            if !matches!(i.status, Status::AwaitingTrust(_)) {
                return;
            }
            i.status = Status::Connecting;
            (std::mem::take(&mut i.pending_keys), i.profile.clone(), i.attempt)
        };
        if let Err(e) = hostkey::trust(&keys) {
            self.update(id, attempt, |i| {
                i.want = false;
                i.status = Status::Error(e);
            });
            return;
        }
        self.log(format!("[{}] 서버 지문을 신뢰 목록에 저장했습니다.", profile.name));
        let me = self.clone();
        std::thread::spawn(move || me.connect_worker(profile, attempt, false, false));
    }

    pub fn reject_trust(&self, id: &str) {
        let mut m = self.mounts.lock().unwrap();
        if let Some(i) = m.get_mut(id) {
            i.pending_keys.clear();
            i.want = false;
            i.status = Status::Idle;
        }
    }

    // ------------------------------------------------------------ 해제
    /// 비동기 해제: rclone 은 대기 중인 업로드가 끝날 때까지 기다린 뒤 종료한다. 화면을 멈추지 않는다.
    pub fn disconnect(self: &Arc<Self>, id: &str) {
        self.start_disconnect(id, false);
    }

    /// 기다리지 않고 해제: 남은 업로드는 다음에 연결할 때 이어지고, SMB 는 열린 파일을 강제로 닫는다.
    pub fn force_disconnect(self: &Arc<Self>, id: &str) {
        self.start_disconnect(id, true);
    }

    fn start_disconnect(self: &Arc<Self>, id: &str, force: bool) {
        self.dismiss_busy_smb(id);
        {
            let mut m = self.mounts.lock().unwrap();
            let Some(i) = m.get_mut(id) else { return };
            i.force |= force;
            if matches!(i.status, Status::Closing(_)) {
                return; // 이미 해제 중(기다리지 말라는 표시만 전달)
            }
            i.want = false;
            i.next_retry = None;
            i.pending_keys.clear();
            i.attempt = self.new_attempt(); // 진행 중인 연결 시도를 무효로 만든다
            if i.child.is_none() && i.drive.is_none() {
                i.status = Status::Idle;
                return;
            }
            i.status = Status::Closing(0);
        }
        let me = self.clone();
        let id = id.to_string();
        std::thread::spawn(move || me.finish_disconnect(&id));
    }

    fn is_forced(&self, id: &str) -> bool {
        self.mounts.lock().unwrap().get(id).is_some_and(|i| i.force)
    }

    fn finish_disconnect(&self, id: &str) {
        let (child, rc, drive, proto, name) = {
            let mut m = self.mounts.lock().unwrap();
            let Some(i) = m.get_mut(id) else { return };
            (i.child.take(), i.rc.take(), i.drive, i.profile.protocol, i.profile.name.clone())
        };
        if let Some(mut c) = child {
            if let Some((port, pass)) = &rc {
                self.wait_uploads(id, &mut c, *port, pass);
                rc_call(*port, pass, "core/quit");
                let t0 = Instant::now();
                while t0.elapsed() < Duration::from_secs(10) {
                    if let Ok(Some(_)) = c.try_wait() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
            if let Ok(None) = c.try_wait() {
                let _ = c.kill();
            }
            let _ = c.wait();
            let dirty = cache::info(id).dirty;
            if dirty > 0 {
                self.log(format!("[{name}] 올라가지 않은 파일 {dirty}개가 이 PC에 남아 있습니다."));
                self.alert(format!("'{name}': NAS로 올라가지 않은 파일 {dirty}개가 이 PC에 남아 있습니다.\n같은 설정으로 다시 연결하면 이어서 올립니다. 그 전에는 캐시를 비우지 마세요."));
            }
        } else if let (Some(d), Protocol::Smb) = (drive, proto) {
            if !smb_disconnect(d, self.is_forced(id)) {
                // 열린 파일이 있음: 연결을 유지하고 사용자에게 묻는다
                if let Some(i) = self.mounts.lock().unwrap().get_mut(id) {
                    i.want = true;
                    i.status = Status::Connected;
                    i.last_smb_check = Instant::now();
                }
                self.log(format!("[{name}] 열린 파일이 있어 해제하지 않았습니다."));
                self.busy_smb.lock().unwrap().push(id.to_string());
                return;
            }
        }
        if let Some(i) = self.mounts.lock().unwrap().get_mut(id) {
            i.drive = None;
            i.force = false;
            i.status = Status::Idle;
        }
        self.log(format!("[{name}] 연결 해제"));
    }

    /// 업로드가 모두 끝나거나 사용자가 기다리지 않겠다고 할 때까지 기다린다.
    fn wait_uploads(&self, id: &str, child: &mut Child, port: u16, pass: &str) {
        let mut unknown = 0u32;
        while !self.is_forced(id) {
            if !matches!(child.try_wait(), Ok(None)) {
                return; // rclone 이 이미 종료됨
            }
            let left = match rc_queue_len(port, pass) {
                Some(n) => {
                    unknown = 0;
                    n
                }
                // 응답이 없다고 '끝남'으로 보지 않는다. 잠시 다시 묻고, 계속 모르면 캐시의 표시로 판단한다.
                None => {
                    unknown += 1;
                    if unknown < 3 { 1 } else { cache::info(id).dirty }
                }
            };
            if left == 0 {
                return;
            }
            self.set_status(id, Status::Closing(left));
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    // ------------------------------------------------------------ 종료
    /// 모든 연결을 해제하고, 끝나면 `quit_ready` 가 true 가 된다.
    pub fn begin_quit(self: &Arc<Self>) {
        self.quitting.store(true, Ordering::SeqCst);
        let ids: Vec<String> = self.mounts.lock().unwrap().keys().cloned().collect();
        for id in ids {
            self.disconnect(&id);
        }
    }

    pub fn is_quitting(&self) -> bool {
        self.quitting.load(Ordering::SeqCst)
    }

    pub fn cancel_quit(&self) {
        self.quitting.store(false, Ordering::SeqCst);
    }

    pub fn force_quit(self: &Arc<Self>) {
        let ids: Vec<String> = self.mounts.lock().unwrap().keys().cloned().collect();
        for id in ids {
            self.force_disconnect(&id);
        }
    }

    fn all_closed(&self) -> bool {
        self.mounts.lock().unwrap().values().all(|i| i.child.is_none() && i.drive.is_none() && i.status.is_free())
    }

    pub fn quit_ready(&self) -> bool {
        self.is_quitting() && self.all_closed()
    }

    /// 창이 바로 닫힐 때의 마지막 정리. 화면이 없어 물어볼 수 없으므로 최대 2분만 기다린다.
    pub fn disconnect_all(self: &Arc<Self>) {
        self.begin_quit();
        let t0 = Instant::now();
        while !self.all_closed() && t0.elapsed() < Duration::from_secs(120) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    #[cfg(test)]
    pub fn disconnect_blocking(self: &Arc<Self>, id: &str) {
        self.disconnect(id);
        while !self.status_of(id).0.is_free() {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    // ------------------------------------------------------------ 드라이브 문자
    fn pick_drive(&self, p: &Profile) -> Result<char, String> {
        let mask = unsafe { GetLogicalDrives() };
        let mut used: Vec<char> = (0..26u32).filter(|i| mask & (1 << i) != 0).map(|i| (b'A' + i as u8) as char).collect();
        // 고르고 예약하는 동안 잠금을 유지한다(동시에 여러 프로필이 연결될 때 같은 문자를 고르지 않도록)
        let mut m = self.mounts.lock().unwrap();
        // 이 앱의 다른 프로필이 이미 쓰거나 예약한 문자
        for (id, i) in m.iter() {
            if *id != p.id {
                used.extend(i.drive);
                used.extend(i.reserved);
            }
        }
        let preferred = p.drive.trim().chars().next().map(|c| c.to_ascii_uppercase()).filter(|c| c.is_ascii_uppercase());
        let mut order: Vec<char> = Vec::new();
        if let Some(c) = preferred {
            order.push(c);
            let start = (c as u8 - b'A') as usize;
            for k in 1..26 {
                order.push((b'A' + ((start + k) % 26) as u8) as char);
            }
        } else {
            order.extend(('D'..='Z').rev());
        }
        let chosen = order
            .into_iter()
            .find(|c| *c >= 'D' && !used.contains(c))
            .ok_or_else(|| "사용 가능한 드라이브 문자가 없습니다.".to_string())?;
        if let Some(i) = m.get_mut(&p.id) {
            i.reserved = Some(chosen);
        }
        Ok(chosen)
    }

    // ------------------------------------------------------------ rclone
    fn start_rclone(&self, p: &Profile, drive: char, attempt: u64) -> Result<(Child, (u16, String)), String> {
        let rclone = rclone_exe();
        if !rclone.exists() {
            return Err("rclone 이 설치되어 있지 않습니다. 화면 위쪽 '준비 상태'에서 [설치] 버튼을 눌러 주세요.".into());
        }
        if !crate::setup::winfsp_installed() {
            return Err("WinFsp(가상 드라이브 드라이버)가 설치되어 있지 않습니다. 화면 위쪽 '준비 상태'에서 [설치] 버튼을 눌러 주세요.".into());
        }
        let pw = creds::get(&creds::pw_key(&p.id)).unwrap_or_default();
        let kp = creds::get(&creds::keypass_key(&p.id)).unwrap_or_default();
        let mut env: Vec<(String, String)> = vec![
            ("RCLONE_CONFIG".into(), config::data_dir().join("rclone-unused.conf").to_string_lossy().into()),
            ("RCLONE_ASK_PASSWORD".into(), "false".into()),
        ];
        let mut e = |k: &str, v: String| env.push((format!("RCLONE_CONFIG_NC_{k}"), v));
        let host = p.host.trim().to_string();
        let remote_path;
        match p.protocol {
            Protocol::Sftp => {
                e("TYPE", "sftp".into());
                e("HOST", host);
                e("PORT", p.port.to_string());
                e("USER", p.user.clone());
                e("KNOWN_HOSTS_FILE", hostkey::known_hosts_path().to_string_lossy().into());
                if p.use_key {
                    e("KEY_FILE", p.key_file.clone());
                    if !kp.is_empty() {
                        e("KEY_FILE_PASS", obscured(&rclone, &creds::keypass_key(&p.id), &kp)?);
                    }
                } else if !pw.is_empty() {
                    e("PASS", obscured(&rclone, &creds::pw_key(&p.id), &pw)?);
                }
                remote_path = p.path.trim().to_string();
            }
            Protocol::Ftp => {
                e("TYPE", "ftp".into());
                e("HOST", host);
                e("PORT", p.port.to_string());
                e("USER", p.user.clone());
                if !pw.is_empty() {
                    e("PASS", obscured(&rclone, &creds::pw_key(&p.id), &pw)?);
                }
                if p.ftps {
                    e("EXPLICIT_TLS", "true".into());
                }
                remote_path = p.path.trim().to_string();
            }
            Protocol::WebDav => {
                let scheme = if p.https { "https" } else { "http" };
                let path = url_path(p.path.trim().trim_start_matches('/'));
                e("TYPE", "webdav".into());
                e("URL", format!("{scheme}://{host}:{}/{path}", p.port));
                e("VENDOR", "other".into());
                e("USER", p.user.clone());
                if !pw.is_empty() {
                    e("PASS", obscured(&rclone, &creds::pw_key(&p.id), &pw)?);
                }
                remote_path = String::new();
            }
            Protocol::Smb => unreachable!(),
        }
        let log_path = config::logs_dir().join(format!("rclone-{}.log", p.id));
        let _ = std::fs::write(&log_path, b"");
        let cache = config::cache_dir().join(&p.id);
        let mut cmd = Command::new(&rclone);
        cmd.arg("mount")
            .arg(format!("NC:{remote_path}"))
            .arg(format!("{drive}:"))
            .args(["--vfs-cache-mode", "full"])
            .args(["--vfs-cache-max-size", &format!("{}G", p.cache_gb.clamp(1, config::MAX_CACHE_GB))])
            .arg("--cache-dir")
            .arg(&cache)
            .args(["--dir-cache-time", "5m"])
            .args(["--vfs-write-back", "3s"])
            .arg("--rc")
            .arg("--volname")
            .arg(&p.name)
            .arg("--log-file")
            .arg(&log_path)
            .args(["--log-level", "INFO"]);
        if let Some(sz) = disk_size_arg(p) {
            cmd.args(["--vfs-disk-space-total-size", &sz]);
        }
        if p.skip_cert_check && matches!(p.protocol, Protocol::WebDav | Protocol::Ftp) {
            cmd.arg("--no-check-certificate");
        }
        // 로컬 제어 API(rc): 해제 전에 대기 중인 업로드를 확인하는 용도. 127.0.0.1 + 무작위 비밀번호, 환경 변수로 전달.
        let rc_port = std::net::TcpListener::bind("127.0.0.1:0").map(|l| l.local_addr().map(|a| a.port()).unwrap_or(0)).unwrap_or(0);
        if rc_port == 0 {
            return Err("로컬 포트를 확보하지 못했습니다.".into());
        }
        let rc_pass = random_secret()?;
        cmd.env("RCLONE_RC_ADDR", format!("127.0.0.1:{rc_port}"));
        cmd.env("RCLONE_RC_USER", "nasconnect");
        cmd.env("RCLONE_RC_PASS", &rc_pass);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("rclone 실행 실패: {e}"))?;
        bind_to_job(&child);

        // 마운트 완료 대기 (최대 30초)
        let start = Instant::now();
        loop {
            if let Ok(Some(_)) = child.try_wait() {
                let tail = tail_of(&log_path, 12);
                self.log(format!("[{}] rclone 로그:\n{}", p.name, tail));
                return Err(friendly_error(&tail));
            }
            if !self.is_current(&p.id, attempt) {
                let _ = child.kill();
                let _ = child.wait();
                return Err("연결이 취소되었습니다.".into());
            }
            let mask = unsafe { GetLogicalDrives() };
            if mask & (1 << (drive as u8 - b'A')) != 0 {
                return Ok((child, (rc_port, rc_pass)));
            }
            if start.elapsed() > Duration::from_secs(30) {
                let _ = child.kill();
                let _ = child.wait();
                let tail = tail_of(&log_path, 12);
                self.log(format!("[{}] rclone 로그:\n{}", p.name, tail));
                return Err(format!("30초 안에 마운트되지 않았습니다. {}", friendly_error(&tail)));
            }
            std::thread::sleep(Duration::from_millis(400));
        }
    }

    // ------------------------------------------------------------ 감시/재연결
    pub fn start_monitor(self: &Arc<Self>) {
        let me = self.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(3));
            me.monitor_tick();
        });
    }

    fn monitor_tick(self: &Arc<Self>) {
        let mut to_retry: Vec<(Profile, u64, Option<char>)> = vec![];
        let mut smb_checks: Vec<(String, u64, char)> = vec![];
        {
            let mut m = self.mounts.lock().unwrap();
            for (id, i) in m.iter_mut() {
                if !i.want {
                    continue;
                }
                match i.status {
                    Status::Connected => {
                        let mut dead = false;
                        if let Some(c) = i.child.as_mut() {
                            if let Ok(Some(_)) = c.try_wait() {
                                dead = true;
                            }
                        } else if i.profile.protocol == Protocol::Smb && i.last_smb_check.elapsed() > Duration::from_secs(30) {
                            i.last_smb_check = Instant::now();
                            if let Some(d) = i.drive {
                                smb_checks.push((id.clone(), i.attempt, d));
                            }
                        }
                        if dead {
                            i.child = None;
                            i.rc = None;
                            i.retries = 1;
                            i.status = Status::Retrying(1);
                            i.next_retry = Some(Instant::now() + RETRY_INTERVAL);
                        }
                    }
                    Status::Retrying(_) => {
                        if i.next_retry.map(|t| t <= Instant::now()).unwrap_or(false) {
                            i.next_retry = None;
                            to_retry.push((i.profile.clone(), i.attempt, i.drive));
                        }
                    }
                    _ => {}
                }
            }
        }
        for (id, attempt, d) in smb_checks {
            let ok = drive_responds(d);
            self.update(&id, attempt, |i| {
                if i.status != Status::Connected {
                    return;
                }
                i.smb_fails = if ok { 0 } else { i.smb_fails + 1 };
                // NAS 디스크가 깨어나는 동안일 수 있어 두 번 연속 실패해야 끊긴 것으로 본다
                if i.smb_fails >= 2 {
                    self.log(format!("[{}] 연결이 끊어진 것을 감지했습니다.", i.profile.name));
                    i.retries = 1;
                    i.status = Status::Retrying(1);
                    i.next_retry = Some(Instant::now() + RETRY_INTERVAL);
                }
            });
        }
        for (p, attempt, drive) in to_retry {
            let me = self.clone();
            std::thread::spawn(move || {
                if let (Some(d), Protocol::Smb) = (drive, p.protocol) {
                    if drive_responds(d) {
                        // 그사이 되살아남: 열린 파일을 건드리지 않고 그대로 쓴다
                        me.update(&p.id, attempt, |i| {
                            i.status = Status::Connected;
                            i.retries = 0;
                            i.smb_fails = 0;
                            i.last_smb_check = Instant::now();
                        });
                        me.log(format!("[{}] 연결이 다시 살아났습니다.", p.name));
                        return;
                    }
                    if !me.is_current(&p.id, attempt) {
                        return;
                    }
                    let _ = smb_disconnect(d, true);
                }
                if !me.update(&p.id, attempt, |i| i.drive = None) {
                    return;
                }
                me.log(format!("[{}] 재연결 시도", p.name));
                me.connect_worker(p, attempt, true, false);
            });
        }
    }
}

// ---------------------------------------------------------------- 헬퍼
pub fn rclone_exe() -> PathBuf {
    config::tools_dir().join("rclone.exe")
}

/// 드라이브가 15초 안에 응답하는지
fn drive_responds(d: char) -> bool {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(std::path::Path::new(&format!("{d}:\\")).exists());
    });
    rx.recv_timeout(Duration::from_secs(15)).unwrap_or(false)
}

/// NAS 의 접속 포트(SMB 는 445)에 잠깐 TCP 접속이 되는지 확인
fn host_reachable(p: &Profile) -> bool {
    use std::net::{TcpStream, ToSocketAddrs};
    let port = if p.protocol == Protocol::Smb { 445 } else { p.port };
    match (p.host.trim(), port).to_socket_addrs() {
        Ok(addrs) => addrs.into_iter().any(|a| TcpStream::connect_timeout(&a, Duration::from_secs(2)).is_ok()),
        Err(_) => false,
    }
}

/// rclone 형식으로 바꾼 비밀번호. 비밀번호가 같으면 항상 같은 값을 돌려준다.
/// `rclone obscure` 는 부를 때마다 결과가 다르고, rclone 은 그 값까지 넣어 캐시 폴더 이름을 정한다.
/// 매번 새로 바꾸면 끊긴 업로드를 이어서 올리지 못하므로, 자격 증명 관리자에 보관해 다시 쓴다.
fn obscured(rclone: &PathBuf, key: &str, pass: &str) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let tag: String = Sha256::digest(pass.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    let key = creds::obscured_key(key);
    if let Some(v) = creds::get(&key) {
        if let Some((t, o)) = v.split_once(':') {
            if t == tag && !o.is_empty() {
                return Ok(o.to_string());
            }
        }
    }
    let o = obscure(rclone, pass)?;
    creds::set(&key, &format!("{tag}:{o}"))?;
    Ok(o)
}

fn obscure(rclone: &PathBuf, pass: &str) -> Result<String, String> {
    let mut child = Command::new(rclone)
        .args(["obscure", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("rclone 실행 실패: {e}"))?;
    child.stdin.take().unwrap().write_all(pass.as_bytes()).map_err(|e| e.to_string())?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { Err("비밀번호 변환에 실패했습니다.".into()) } else { Ok(s) }
}

fn tail_of(path: &PathBuf, n: usize) -> String {
    let s = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// rclone 의 영어 오류를 한국어 해결 안내로 바꾼다. 알 수 없으면 원문을 보여준다.
pub fn friendly_error(raw: &str) -> String {
    let l = raw.to_lowercase();
    let rules: [(&[&str], &str); 12] = [
        (&["knownhosts: key mismatch", "host key", "knownhosts: key is unknown"], "서버 지문 검증에 실패했습니다. 서버가 바뀌었거나 신뢰 목록(known_hosts)에 없는 서버입니다."),
        (&["unable to authenticate", "permission denied", "authentication failed", "530 ", "401 unauthorized", "login incorrect"], "인증에 실패했습니다. 사용자 이름과 비밀번호(또는 키 파일)를 확인해 주세요."),
        (&["no such host", "lookup "], "호스트 이름을 찾을 수 없습니다. 주소를 확인하고, 같은 네트워크에 연결되어 있는지 확인해 주세요."),
        (&["connection refused", "actively refused"], "서버가 연결을 거부했습니다. 포트 번호와 NAS의 해당 서비스(SFTP/FTP/WebDAV) 사용 설정을 확인해 주세요."),
        (&["i/o timeout", "timed out", "deadline exceeded", "network is unreachable", "no route to host"], "서버에 도달하지 못했습니다(시간 초과). 현재 네트워크에서 NAS 주소로 접근 가능한지 확인해 주세요."),
        (&["x509", "certificate"], "서버 인증서를 신뢰할 수 없습니다. 자체 서명 인증서라면 프로필에서 '인증서 검증 건너뛰기'를 켜 주세요."),
        (&["winfsp", "cannot find winfsp", "fuse"], "WinFsp 드라이버를 사용할 수 없습니다. 준비 상태에서 WinFsp 를 설치한 뒤 다시 시도해 주세요."),
        (&["drive letter", "already in use", "already exists", "mount point"], "드라이브 문자가 이미 사용 중입니다. 다른 문자를 선택하거나 비워 두세요."),
        (&["couldn't find root directory", "directory not found", "no such file", "not found"], "시작 경로를 찾을 수 없습니다. 경로를 확인해 주세요."),
        (&["tls:", "ssl"], "TLS/SSL 연결에 실패했습니다. FTPS/HTTPS 설정과 포트를 확인해 주세요."),
        (&["ssh: handshake", "ssh: "], "SSH 연결에 실패했습니다. 포트(기본 22)와 NAS의 SSH/SFTP 사용 설정을 확인해 주세요."),
        (&["access is denied", "access denied"], "접근이 거부되었습니다. 계정 권한을 확인해 주세요."),
    ];
    for (keys, msg) in rules {
        if keys.iter().any(|k| l.contains(k)) {
            return msg.to_string();
        }
    }
    let t = raw.trim();
    if t.is_empty() { "알 수 없는 오류로 마운트에 실패했습니다. 로그 보기를 확인해 주세요.".into() } else { format!("마운트 실패: {}", t.lines().last().unwrap_or(t)) }
}

/// 앱이 비정상 종료돼도 자식 rclone 이 남지 않도록 Job Object(KILL_ON_JOB_CLOSE)에 묶는다.
fn bind_to_job(child: &Child) {
    use std::os::windows::io::AsRawHandle;
    use std::sync::OnceLock;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    static JOB: OnceLock<isize> = OnceLock::new();
    let job = *JOB.get_or_init(|| unsafe {
        let Ok(h) = CreateJobObjectW(None, PCWSTR::null()) else { return 0 };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let _ = SetInformationJobObject(
            h,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        h.0 as isize
    });
    if job != 0 {
        unsafe {
            let _ = AssignProcessToJobObject(HANDLE(job as *mut core::ffi::c_void), HANDLE(child.as_raw_handle()));
        }
    }
}

/// 탐색기에 보일 전체 용량 인자 (예: "8192G"). 0 이하면 지정하지 않는다.
fn disk_size_arg(p: &Profile) -> Option<String> {
    if !p.disk_tb.is_finite() || p.disk_tb <= 0.0 {
        return None;
    }
    let gb = (p.disk_tb.min(config::MAX_DISK_TB) as f64 * 1024.0).round() as u64;
    (gb > 0).then(|| format!("{gb}G"))
}

fn random_secret() -> Result<String, String> {
    use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
    let mut b = [0u8; 16];
    unsafe { BCryptGenRandom(None, &mut b, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }
        .ok()
        .map_err(|e| format!("난수 생성 실패: {e}"))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn rc_post(port: u16, pass: &str, path: &str) -> Option<String> {
    use base64::Engine;
    let auth = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("nasconnect:{pass}")));
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(5)))
        .http_status_as_error(false)
        .build()
        .into();
    let mut r = agent
        .post(format!("http://127.0.0.1:{port}/{path}"))
        .header("Authorization", auth)
        .header("Content-Type", "application/json")
        .send("{}")
        .ok()?;
    r.body_mut().read_to_string().ok()
}

fn rc_call(port: u16, pass: &str, path: &str) {
    let _ = rc_post(port, pass, path);
}

/// 아직 NAS 로 올라가지 않은 파일 수. 확인 불가면 None.
fn rc_queue_len(port: u16, pass: &str) -> Option<usize> {
    let body = rc_post(port, pass, "vfs/queue")?;
    let v: serde_json::Value = serde_json::from_str(&body).ok()?;
    Some(v.get("queue")?.as_array()?.len())
}

/// 주소에서 다른 뜻으로 읽히는 `#`, `?`, `%` 를 바꾼다. 이미 `%20` 처럼 적은 부분은 그대로 둔다.
fn url_path(path: &str) -> String {
    let b = path.as_bytes();
    let mut out = String::with_capacity(path.len());
    for (i, c) in path.char_indices() {
        match c {
            '#' => out.push_str("%23"),
            '?' => out.push_str("%3F"),
            '%' if !(b.len() > i + 2 && b[i + 1].is_ascii_hexdigit() && b[i + 2].is_ascii_hexdigit()) => out.push_str("%25"),
            c => out.push(c),
        }
    }
    out
}

/// rclone 이 지금 쓰는 캐시 폴더 이름 (예: "NC{yVMcM}")
fn rc_cache_folder(port: u16, pass: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(&rc_post(port, pass, "vfs/stats")?).ok()?;
    cache_folder_of(v.get("diskCache")?.get("path")?.as_str()?)
}

/// `...\<프로필 id>\vfs\NC{..}\하위\경로` 에서 `NC{..}` 부분
fn cache_folder_of(path: &str) -> Option<String> {
    let mut parts = path.split(['\\', '/']).skip_while(|s| *s != "vfs").skip(1);
    parts.next().filter(|s| s.starts_with("NC")).map(|s| s.to_string())
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn smb_connect(p: &Profile, drive: char) -> Result<(), String> {
    let share = p.path.trim().trim_matches(|c| c == '\\' || c == '/');
    if share.is_empty() {
        return Err("SMB 공유 이름을 입력해 주세요.".into());
    }
    let remote = format!(r"\\{}\{}", p.host.trim(), share.replace('/', "\\"));
    let mut local = wide(&format!("{drive}:"));
    let mut rem = wide(&remote);
    let nr = NETRESOURCEW {
        dwType: RESOURCETYPE_DISK,
        lpLocalName: PWSTR(local.as_mut_ptr()),
        lpRemoteName: PWSTR(rem.as_mut_ptr()),
        ..Default::default()
    };
    let pw = creds::get(&creds::pw_key(&p.id)).unwrap_or_default();
    let wpw = wide(&pw);
    let wuser = wide(&p.user);
    let r = unsafe {
        WNetAddConnection2W(
            &nr,
            if pw.is_empty() { PCWSTR::null() } else { PCWSTR(wpw.as_ptr()) },
            if p.user.is_empty() { PCWSTR::null() } else { PCWSTR(wuser.as_ptr()) },
            NET_CONNECT_FLAGS(0),
        )
    };
    if r == NO_ERROR {
        return Ok(());
    }
    Err(match r.0 {
        1203 | 1222 | 121 => "SMB 서버에 연결할 수 없습니다. 주소와 네트워크 연결, NAS의 SMB 사용 설정을 확인해 주세요.".into(),
        53 | 67 => format!("네트워크 경로를 찾을 수 없습니다({remote}). 호스트 주소와 공유 이름을 확인해 주세요."),
        85 => "드라이브 문자가 이미 사용 중입니다.".into(),
        86 | 1326 => "사용자 이름 또는 비밀번호가 올바르지 않습니다.".into(),
        1219 => "같은 서버에 다른 계정으로 이미 연결되어 있습니다. 기존 연결(탐색기/net use)을 끊은 뒤 다시 시도해 주세요.".into(),
        5 => "접근이 거부되었습니다. 계정의 공유 폴더 권한을 확인해 주세요.".into(),
        1231 | 1225 | 64 => "서버에 연결할 수 없습니다. 네트워크 상태와 NAS의 SMB 사용 설정을 확인해 주세요.".into(),
        c => format!("SMB 연결 실패 (오류 코드 {c})"),
    })
}

/// 해제했으면(이미 끊겨 있었어도) true. `force` 가 아닐 때 열린 파일이 있으면 끊지 않고 false.
fn smb_disconnect(drive: char, force: bool) -> bool {
    const ERROR_OPEN_FILES: u32 = 2401;
    const ERROR_DEVICE_IN_USE: u32 = 2404;
    let l = wide(&format!("{drive}:"));
    let r = unsafe { WNetCancelConnection2W(PCWSTR(l.as_ptr()), NET_CONNECT_FLAGS(0), force) };
    force || !matches!(r.0, ERROR_OPEN_FILES | ERROR_DEVICE_IN_USE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_secret_is_32_hex_and_unique() {
        let v: std::collections::HashSet<String> = (0..100).map(|_| random_secret().unwrap()).collect();
        assert_eq!(v.len(), 100);
        assert!(v.iter().all(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())));
    }

    #[test]
    fn stale_attempt_cannot_touch_newer_state() {
        let m = Manager::new();
        let p = Profile::default();
        let mut info = MountInfo::new(p.clone());
        info.want = true;
        info.attempt = m.new_attempt();
        let old = info.attempt;
        info.status = Status::Connecting;
        m.mounts.lock().unwrap().insert(p.id.clone(), info);
        m.disconnect(&p.id);
        assert_eq!(m.status_of(&p.id).0, Status::Idle);
        // 바로 다시 연결한 것처럼 만든다: 이전 시도는 want 가 true 여도 상태를 바꿀 수 없다
        let new = m.new_attempt();
        {
            let mut g = m.mounts.lock().unwrap();
            let i = g.get_mut(&p.id).unwrap();
            i.want = true;
            i.attempt = new;
            i.status = Status::Connecting;
        }
        assert!(!m.update(&p.id, old, |i| i.status = Status::Connected));
        assert_eq!(m.status_of(&p.id).0, Status::Connecting);
        assert!(m.update(&p.id, new, |i| i.status = Status::Connected));
        // 삭제된 프로필도 마찬가지
        m.mounts.lock().unwrap().remove(&p.id);
        assert!(!m.update(&p.id, new, |_| {}));
    }

    #[test]
    fn quit_waits_for_closing_mounts() {
        let m = Manager::new();
        let p = Profile::default();
        let mut info = MountInfo::new(p.clone());
        info.status = Status::Closing(1);
        m.mounts.lock().unwrap().insert(p.id.clone(), info);
        assert!(!m.quit_ready());
        m.begin_quit();
        assert!(!m.quit_ready(), "해제 중인 연결이 있으면 종료하지 않는다");
        assert!(m.with_unmounted(&p.id, || ()).is_none(), "해제 중에는 캐시를 건드리지 않는다");
        m.force_quit();
        assert!(m.is_forced(&p.id));
        m.set_status(&p.id, Status::Idle);
        assert!(m.quit_ready());
        assert!(m.with_unmounted(&p.id, || ()).is_some());
    }

    #[test]
    fn url_path_escapes_only_ambiguous_characters() {
        assert_eq!(url_path("공유/C# 자료?/100%"), "공유/C%23 자료%3F/100%25");
        assert_eq!(url_path("my%20folder/a%2"), "my%20folder/a%252");
    }

    #[test]
    fn finds_cache_folder_name() {
        assert_eq!(cache_folder_of(r"\\?\C:\x\cache\abc\vfs\NC{yVMcM}").as_deref(), Some("NC{yVMcM}"));
        assert_eq!(cache_folder_of(r"\\?\C:\x\cache\abc\vfs\NC{yVMcM}\하위\vfs").as_deref(), Some("NC{yVMcM}"));
        assert_eq!(cache_folder_of(r"C:\x"), None);
    }

    #[test]
    fn friendly_errors_are_korean() {
        assert!(friendly_error("Failed to create file system: ssh: unable to authenticate").contains("인증"));
        assert!(friendly_error("dial tcp: lookup nas.local: no such host").contains("호스트 이름"));
        assert!(friendly_error("connectex: the target machine actively refused it").contains("거부"));
        assert!(friendly_error("x509: certificate signed by unknown authority").contains("인증서"));
        assert!(friendly_error("").contains("알 수 없는"));
    }

    #[test]
    fn drive_picker_skips_used_and_respects_preference() {
        let m = Manager::new();
        let mut p = Profile::default();
        let d = m.pick_drive(&p).unwrap();
        assert!(('D'..='Z').contains(&d));
        let mask = unsafe { GetLogicalDrives() };
        assert_eq!(mask & (1 << (d as u8 - b'A')), 0, "picked an in-use letter");
        p.drive = "C".into();
        assert_ne!(m.pick_drive(&p).unwrap(), 'C');
    }

    #[test]
    fn smb_unreachable_gives_readable_error() {
        let mut p = Profile::default();
        p.host = "127.0.0.1".into();
        p.path = "nonexistent_share_for_test".into();
        let r = smb_connect(&p, 'Y');
        assert!(r.is_err());
        println!("SMB error: {}", r.unwrap_err());
    }

    #[test]
    fn host_reachable_detects_open_and_closed_port() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let mut p = Profile::default();
        p.protocol = Protocol::WebDav;
        p.host = "127.0.0.1".into();
        p.port = port;
        assert!(host_reachable(&p));
        drop(l);
        assert!(!host_reachable(&p), "닫힌 포트는 응답 없음");
        p.host = "이름없는서버.invalid".into();
        assert!(!host_reachable(&p));
    }

    #[test]
    fn wait_for_network_returns_immediately_when_up_and_stops_when_cancelled() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut p = Profile::default();
        p.protocol = Protocol::WebDav;
        p.host = "127.0.0.1".into();
        p.port = l.local_addr().unwrap().port();
        let m = Manager::new();
        // 연결을 원하는 상태(want=true) + 응답함 -> 기다림 없이 true, 상태는 Connecting
        let mut info = MountInfo::new(p.clone());
        info.want = true;
        info.status = Status::WaitingNetwork(120);
        m.mounts.lock().unwrap().insert(p.id.clone(), info);
        let t0 = Instant::now();
        assert!(m.wait_for_network(&p, 0));
        assert!(t0.elapsed() < Duration::from_secs(3));
        assert_eq!(m.status_of(&p.id).0, Status::Connecting);
        // 사용자가 해제(want=false)했으면 즉시 false
        m.mounts.lock().unwrap().get_mut(&p.id).unwrap().want = false;
        assert!(!m.wait_for_network(&p, 0));
        // 해제된 프로필의 상태를 대기 루프가 덮어쓰지 않는다
        m.mounts.lock().unwrap().get_mut(&p.id).unwrap().status = Status::Idle;
        assert!(!m.wait_for_network(&p, 0));
        assert_eq!(m.status_of(&p.id).0, Status::Idle);
    }

    #[test]
    fn wait_timeout_stops_quietly_as_unreachable_without_retry() {
        // 닫힌 포트(응답 없음)
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let mut p = Profile::default();
        p.protocol = Protocol::WebDav;
        p.host = "127.0.0.1".into();
        p.port = port;
        let m = Manager::new();
        let mut info = MountInfo::new(p.clone());
        info.want = true;
        info.status = Status::WaitingNetwork(1);
        m.mounts.lock().unwrap().insert(p.id.clone(), info);
        assert!(!m.wait_for_network_secs(&p, 0, 1));
        assert_eq!(m.status_of(&p.id).0, Status::Unreachable);
        let g = m.mounts.lock().unwrap();
        assert!(!g[&p.id].want && g[&p.id].next_retry.is_none(), "재시도 예약 없음");
        assert!(Status::Unreachable.is_free());
    }

    #[test]
    fn connect_checked_skips_unreachable_without_error() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let mut p = Profile::default();
        p.protocol = Protocol::WebDav;
        p.host = "127.0.0.1".into();
        p.port = port;
        let m = Manager::new();
        m.connect_checked(p.clone());
        let t0 = Instant::now();
        loop {
            let st = m.status_of(&p.id).0;
            if st == Status::Unreachable {
                break;
            }
            assert!(!matches!(st, Status::Error(_)), "오류가 되면 안 됨: {st:?}");
            assert!(t0.elapsed() < Duration::from_secs(10), "시간 초과: {st:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn pick_drive_reserves_so_parallel_connects_get_different_letters() {
        let m = Manager::new();
        let a = Profile::default();
        let b = Profile::default();
        for p in [&a, &b] {
            m.mounts.lock().unwrap().insert(p.id.clone(), MountInfo::new(p.clone()));
        }
        let da = m.pick_drive(&a).unwrap();
        let db = m.pick_drive(&b).unwrap();
        assert_ne!(da, db, "자동 선택 문자가 겹치면 안 됨");
        // 예약을 비우면 다시 같은 문자를 고를 수 있다
        m.mounts.lock().unwrap().get_mut(&a.id).unwrap().reserved = None;
        assert_eq!(m.pick_drive(&a).unwrap(), da);
    }

    #[test]
    fn disk_size_arg_formats_and_clamps() {
        let mut p = Profile::default();
        assert_eq!(disk_size_arg(&p), None);
        p.disk_tb = 8.0;
        assert_eq!(disk_size_arg(&p).as_deref(), Some("8192G"));
        p.disk_tb = 0.5;
        assert_eq!(disk_size_arg(&p).as_deref(), Some("512G"));
        p.disk_tb = 99999.0;
        assert_eq!(disk_size_arg(&p).as_deref(), Some("1024000G"));
        p.disk_tb = f32::NAN;
        assert_eq!(disk_size_arg(&p), None);
    }

    #[test]
    fn smb_requires_share_name() {
        let mut p = Profile::default();
        p.host = "127.0.0.1".into();
        assert!(smb_connect(&p, 'Y').unwrap_err().contains("공유 이름"));
    }
}
