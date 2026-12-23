//! egui 화면: 준비 상태, 프로필 목록, 편집 폼, 연결/해제, 로그 창.
use crate::cache::{self, CacheInfo};
use crate::config::{self, Config, Profile, Protocol};
use crate::creds;
use crate::mount::{Manager, Status};
use crate::{setup, tray};
use eframe::egui::{self, Color32, RichText};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const GREEN: Color32 = Color32::from_rgb(46, 160, 67);
const YELLOW: Color32 = Color32::from_rgb(220, 160, 20);
const RED: Color32 = Color32::from_rgb(210, 50, 50);
const GRAY: Color32 = Color32::from_rgb(130, 135, 145);

#[derive(Default)]
struct Task {
    busy: bool,
    msg: String,
    error: bool,
    done_flag: bool,
    latest_rclone: Option<String>,
}

/// 설정 팝업에서 편집 중인 임시 복사본. [적용]을 눌러야 실제 설정과 비밀번호에 반영된다.
pub struct Draft {
    orig: Profile,
    p: Profile,
    pw: String,
    keypass: String,
    /// [적용]하면 저장된 비밀번호/키 암호를 지운다
    clear_pw: bool,
    clear_keypass: bool,
    is_new: bool,
}

/// 캐시 검사와 삭제는 오래 걸릴 수 있어 별도 스레드에서 한다
#[derive(Default)]
struct CacheJob {
    running: usize,
    rows: Option<Vec<(String, CacheInfo)>>,
    errors: Vec<String>,
}

enum CacheAction {
    /// 미업로드 파일이 없을 때만 비운다
    ClearIfUploaded(String),
    /// 사용자가 확인했으므로 미업로드 파일이 있어도 비운다
    Clear(String),
}

impl Draft {
    fn new(p: Profile, is_new: bool) -> Self {
        Draft { orig: p.clone(), p, pw: String::new(), keypass: String::new(), clear_pw: false, clear_keypass: false, is_new }
    }
    /// 저장할 변경이 있는가 (새 프로필은 항상 저장 대상)
    fn changed(&self) -> bool {
        self.is_new || self.p != self.orig || !self.pw.is_empty() || !self.keypass.is_empty() || self.clear_pw || self.clear_keypass
    }
}

pub struct App {
    cfg: Config,
    mgr: Arc<Manager>,
    sel: Option<usize>,
    draft: Option<Draft>,
    confirm_discard: bool,
    task: Arc<Mutex<Task>>,
    rclone_ok: bool,
    winfsp_ok: bool,
    rclone_ver: Option<String>,
    last_probe: Instant,
    show_log: bool,
    confirm_delete: bool,
    notice: String,
    cred_cache: Option<(String, bool, bool)>,
    start_hidden: Option<Instant>,
    /// 삭제 확인 창에 보일 캐시 정보 (None = 확인 중)
    delete_info: Arc<Mutex<Option<CacheInfo>>>,
    cache_job: Arc<Mutex<CacheJob>>,
    show_cache: bool,
    /// 설정 팝업(선택된 프로필 편집)
    show_settings: bool,
    /// 끌어서 순서를 바꾸는 중인 카드/그룹
    drag: Option<DragItem>,
    cache_rows: Vec<(String, CacheInfo)>,
    confirm_clear: Option<(String, CacheInfo)>,
    /// 설정 파일을 읽지 못함: 처음 저장할 때 원본을 보관해야 함
    load_failed: bool,
    /// 알림 창의 내용 (설정 파일 문제, 올라가지 않은 파일)
    config_alert: Option<String>,
    ctx: egui::Context,
}


/// 끌고 있는 대상
#[derive(Clone, PartialEq)]
enum DragItem {
    Card(String),
    Group(String),
}

/// 목록 화면에서 사용자가 한 동작(그린 뒤에 한꺼번에 처리)
#[derive(Default)]
struct ListActions {
    add: bool,
    connect: Option<usize>,
    disconnect: Option<String>,
    /// 업로드를 기다리지 않고 해제
    force: Option<String>,
    settings: Option<usize>,
    /// [모두 연결]/[그룹 연결]: 서버가 응답하는 것만 연결할 프로필 위치
    connect_checked: Vec<usize>,
    disconnect_ids: Vec<String>,
    move_card: Option<(String, usize)>,
    move_group: Option<(String, usize)>,
    toggle_group: Option<String>,
    drag_started: Option<DragItem>,
    drag_stopped: bool,
}

pub fn setup_fonts(ctx: &egui::Context) {
    // 메모리 절약: 한글 폰트(맑은 고딕)만 올린다. 영문/숫자도 이 폰트에 들어 있다.
    // 시스템 폰트를 못 읽으면 egui 기본 폰트로 되돌린다.
    let mut fonts = egui::FontDefinitions::empty();
    let mut loaded = false;
    for name in ["malgun.ttf", "malgunsl.ttf"] {
        let p = std::path::Path::new(r"C:\Windows\Fonts").join(name);
        if let Ok(bytes) = std::fs::read(&p) {
            fonts.font_data.insert("korean".into(), Arc::new(egui::FontData::from_owned(bytes)));
            for fam in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts.families.entry(fam).or_default().push("korean".into());
            }
            loaded = true;
            break;
        }
    }
    if !loaded {
        fonts = egui::FontDefinitions::default();
    }
    ctx.set_fonts(fonts);
    ctx.global_style_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.spacing.button_padding = egui::vec2(10.0, 5.0);
    });
}

impl App {
    pub fn new(ctx: egui::Context, mgr: Arc<Manager>) -> Self {
        let (cfg, load_err) = match config::load() {
            Ok(c) => (c, None),
            Err(e) => (Config::default(), Some(e)),
        };
        mgr.sync_profiles(&cfg.profiles);
        // 데이터 폴더를 따로 지정한 시험용 실행은 자동 시작 등록을 건드리지 않는다
        if cfg.start_with_windows && std::env::var_os("NASCONNECT_DATA_DIR").is_none() {
            repair_autostart();
        }
        let mut a = App {
            sel: if cfg.profiles.is_empty() { None } else { Some(0) },
            cfg,
            mgr,
            draft: None,
            confirm_discard: false,
            task: Arc::new(Mutex::new(Task::default())),
            rclone_ok: false,
            winfsp_ok: false,
            rclone_ver: None,
            last_probe: Instant::now() - Duration::from_secs(60),
            show_log: false,
            confirm_delete: false,
            notice: String::new(),
            cred_cache: None,
            start_hidden: std::env::args().any(|a| a == "--tray").then(Instant::now),
            delete_info: Arc::default(),
            cache_job: Arc::default(),
            show_cache: false,
            show_settings: false,
            drag: None,
            cache_rows: vec![],
            confirm_clear: None,
            load_failed: load_err.is_some(),
            config_alert: load_err.map(|e| format!("{e}\n\n원본 파일은 그대로 있습니다. 새로 저장하면 원본은 .bak 파일로 보관합니다.")),
            ctx,
        };
        a.probe();
        a
    }

    /// 시작 시 자동 연결
    pub fn auto_connect(&self) {
        for p in self.cfg.profiles.iter().filter(|p| p.auto_connect) {
            self.mgr.connect(p.clone(), true);
        }
    }

    fn probe(&mut self) {
        self.rclone_ok = setup::rclone_installed();
        self.winfsp_ok = setup::winfsp_installed();
        if self.rclone_ok && self.rclone_ver.is_none() {
            self.rclone_ver = setup::rclone_version();
        }
        if !self.rclone_ok {
            self.rclone_ver = None;
        }
        self.last_probe = Instant::now();
    }

    fn save(&mut self) {
        if let Err(e) = self.save_file() {
            self.notice = e;
        }
        self.mgr.sync_profiles(&self.cfg.profiles);
    }

    fn save_file(&mut self) -> Result<(), String> {
        if self.load_failed {
            // 읽지 못한 원본을 덮어쓰지 않도록 먼저 보관. 실패하면 저장하지 않음
            let backup = config::set_aside(&config::config_path())?;
            self.load_failed = false;
            self.config_alert = backup.map(|b| format!("읽지 못한 기존 설정 파일을 보관했습니다.\n{}", b.display()));
        }
        config::save(&self.cfg)
    }

    fn ui_config_alert(&mut self, ctx: &egui::Context) {
        let Some(msg) = self.config_alert.clone() else { return };
        egui::Window::new("알림")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_max_width(480.0);
                ui.label(msg);
                ui.add_space(6.0);
                if ui.button("확인").clicked() {
                    self.config_alert = None;
                }
            });
    }

    /// 설정 팝업의 편집 내용을 실제 설정과 자격 증명 관리자에 반영
    fn apply_draft(&mut self) {
        let Some(d) = self.draft.take() else { return };
        let mut d = d;
        d.p.group = d.p.group.trim().to_string();
        let id = d.p.id.clone();
        if d.clear_pw {
            creds::delete(&creds::pw_key(&id));
        }
        if d.clear_keypass {
            creds::delete(&creds::keypass_key(&id));
        }
        if !d.pw.is_empty() {
            if let Err(e) = creds::set(&creds::pw_key(&id), &d.pw) {
                self.notice = e;
            }
        }
        if !d.keypass.is_empty() {
            if let Err(e) = creds::set(&creds::keypass_key(&id), &d.keypass) {
                self.notice = e;
            }
        }
        match self.cfg.profiles.iter().position(|q| q.id == id) {
            Some(pos) => self.cfg.profiles[pos] = d.p,
            None => {
                self.cfg.profiles.push(d.p);
                self.sel = Some(self.cfg.profiles.len() - 1);
            }
        }
        self.cred_cache = None;
        self.save();
        self.show_settings = false;
        self.confirm_discard = false;
    }

    /// 설정 팝업을 버리고 닫는다
    fn discard_draft(&mut self) {
        self.draft = None;
        self.show_settings = false;
        self.confirm_discard = false;
    }

    fn run_task(&self, f: impl FnOnce(&dyn Fn(&str)) -> Result<String, String> + Send + 'static) {
        {
            let mut t = self.task.lock().unwrap();
            if t.busy {
                return;
            }
            t.busy = true;
            t.error = false;
            t.msg = "작업 중...".into();
        }
        let task = self.task.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let (t2, c2) = (task.clone(), ctx.clone());
            let progress = move |m: &str| {
                t2.lock().unwrap().msg = m.to_string();
                c2.request_repaint();
            };
            let r = f(&progress);
            let mut t = task.lock().unwrap();
            t.busy = false;
            t.done_flag = true;
            match r {
                Ok(m) => {
                    t.msg = m;
                    t.error = false;
                }
                Err(e) => {
                    t.msg = e;
                    t.error = true;
                }
            }
            ctx.request_repaint();
        });
    }

    fn status_color(s: &Status) -> Color32 {
        match s {
            Status::Connected => GREEN,
            Status::Connecting | Status::WaitingNetwork(_) | Status::Retrying(_) | Status::AwaitingTrust(_) | Status::Closing(_) => YELLOW,
            Status::Unreachable => GRAY,
            Status::Error(_) => RED,
            Status::Idle => GRAY,
        }
    }

    fn status_text(s: &Status, drive: Option<char>) -> String {
        match s {
            Status::Idle => "연결 안 됨".into(),
            Status::Connecting => "연결 중...".into(),
            Status::Unreachable => "서버 응답 없음 - 연결하지 않음".into(),
            Status::WaitingNetwork(n) => format!("네트워크(NAS) 응답 대기 중... (최대 {}분 {:02}초 남음)", n / 60, n % 60),
            Status::Connected => format!("연결됨 ({}:)", drive.unwrap_or('?')),
            Status::Retrying(n) => format!("연결이 끊겨 재시도 대기 중 ({n}/3)"),
            Status::Error(_) => "오류".into(),
            Status::AwaitingTrust(_) => "서버 지문 확인 필요".into(),
            Status::Closing(0) => "해제 중...".into(),
            Status::Closing(n) => format!("해제 중... 남은 업로드 {n}개를 NAS로 올리는 중 (끝나면 자동으로 해제됩니다)"),
        }
    }

    // -------------------------------------------------------------- 준비 상태 패널
    fn ui_ready(&mut self, ui: &mut egui::Ui) {
        let (busy, msg, err, done, latest) = {
            let mut t = self.task.lock().unwrap();
            let r = (t.busy, t.msg.clone(), t.error, t.done_flag, t.latest_rclone.clone());
            t.done_flag = false;
            r
        };
        if done {
            self.probe();
            self.rclone_ver = None;
            self.probe();
        }
        if self.last_probe.elapsed() > Duration::from_secs(5) && !busy {
            self.probe();
        }
        let all_ok = self.rclone_ok && self.winfsp_ok;
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("준비 상태").strong());
            ui.label(RichText::new("●").color(if self.rclone_ok { GREEN } else { RED }));
            match (&self.rclone_ver, self.rclone_ok) {
                (Some(v), true) => ui.label(format!("rclone {v}")),
                (_, true) => ui.label("rclone"),
                _ => ui.label("rclone 없음"),
            };
            ui.label(RichText::new("●").color(if self.winfsp_ok { GREEN } else { RED }));
            ui.label(if self.winfsp_ok { "WinFsp" } else { "WinFsp 없음" });
            if all_ok {
                ui.label(RichText::new("준비 완료").color(GREEN));
            } else {
                ui.label(RichText::new("(SMB만 쓸 때는 필요 없습니다)").weak());
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.add_enabled_ui(!busy, |ui| {
                if !self.rclone_ok && ui.button("rclone 설치").clicked() {
                    self.run_task(|p| setup::install_rclone(p));
                }
                if !self.winfsp_ok && ui.button("WinFsp 설치").clicked() {
                    self.run_task(|p| setup::install_winfsp(p));
                }
                if !all_ok && ui.button("파일 직접 선택...").on_hover_text("인터넷이 막힌 PC: rclone.exe / rclone zip / WinFsp .msi 를 직접 고릅니다").clicked() {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("rclone / WinFsp", &["exe", "zip", "msi"])
                        .pick_file()
                    {
                        self.run_task(move |p| setup::install_from_file(&path, p));
                    }
                }
                if self.rclone_ok && ui.button("rclone 업데이트 확인").clicked() {
                    let installed = self.rclone_ver.clone();
                    let any_active = self.cfg.profiles.iter().any(|p| {
                        p.protocol != Protocol::Smb && !self.mgr.status_of(&p.id).0.is_free()
                    });
                    let task = self.task.clone();
                    if any_active {
                        self.notice = "업데이트 확인 전에 WebDAV/FTP/SFTP 연결을 모두 해제해 주세요.".into();
                    } else {
                        self.run_task(move |_| {
                            let latest = setup::latest_rclone_version()?;
                            task.lock().unwrap().latest_rclone = Some(latest.clone());
                            if installed.as_deref() == Some(latest.as_str()) {
                                Ok(format!("rclone 이 이미 최신입니다 ({latest})"))
                            } else {
                                Ok(format!("새 버전 {latest} 이(가) 있습니다. 아래 [업데이트] 버튼을 눌러 주세요."))
                            }
                        });
                    }
                }
                if let Some(l) = &latest {
                    if self.rclone_ok && self.rclone_ver.as_deref() != Some(l.as_str()) && ui.button(format!("rclone {l} 로 업데이트")).clicked() {
                        self.task.lock().unwrap().latest_rclone = None;
                        self.run_task(|p| setup::install_rclone(p));
                    }
                }
            });
            if busy {
                ui.spinner();
            }
            if !msg.is_empty() {
                ui.label(RichText::new(&msg).color(if err { RED } else { Color32::GRAY }));
            }
        });
    }

    // -------------------------------------------------------------- 편집 폼
    fn ui_form(&mut self, ui: &mut egui::Ui) {
        let Some(mut d) = self.draft.take() else { return };
        let id = d.p.id.clone();
        let (has_pw, has_kp) = match &self.cred_cache {
            Some((cid, a, b)) if *cid == id => (*a, *b),
            _ => {
                let a = creds::exists(&creds::pw_key(&id));
                let b = creds::exists(&creds::keypass_key(&id));
                self.cred_cache = Some((id.clone(), a, b));
                (a, b)
            }
        };
        let (status, _drive) = self.mgr.status_of(&id);
        let locked = Self::is_locked(&status);
        let mut changed = false;
        // 다른 프로필이 이미 지정한 드라이브 문자 -> 그 프로필 이름
        let taken = self.taken_drives(&id);
        let groups = config::group_names(&self.cfg.profiles);

        {
            let p = &mut d.p;
            ui.add_enabled_ui(!locked, |ui| {
                egui::Grid::new("form").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                    ui.label("이름");
                    changed |= ui.add(egui::TextEdit::singleline(&mut p.name).desired_width(280.0)).changed();
                    ui.end_row();

                    ui.label("그룹");
                    ui.horizontal(|ui| {
                        changed |= ui.add(egui::TextEdit::singleline(&mut p.group).hint_text("예: 회사, 집 (비우면 그룹 없음)").desired_width(200.0)).changed();
                        egui::ComboBox::from_id_salt("grp").selected_text("목록").width(70.0).show_ui(ui, |ui| {
                            if ui.selectable_label(p.group.trim().is_empty(), "(그룹 없음)").clicked() {
                                p.group.clear();
                                changed = true;
                                ui.close();
                            }
                            for g in &groups {
                                if ui.selectable_label(p.group.trim() == g, g).clicked() {
                                    p.group = g.clone();
                                    changed = true;
                                    ui.close();
                                }
                            }
                        });
                    });
                    ui.end_row();

                    ui.label("프로토콜");
                    let old = p.protocol;
                    egui::ComboBox::from_id_salt("proto").selected_text(p.protocol.label()).show_ui(ui, |ui| {
                        for pr in Protocol::ALL {
                            ui.selectable_value(&mut p.protocol, pr, pr.label());
                        }
                    });
                    if p.protocol != old {
                        if p.port == old.default_port() || p.port == 0 {
                            p.port = p.protocol.default_port();
                        }
                        changed = true;
                    }
                    ui.end_row();

                    ui.label("호스트 / IP");
                    changed |= ui.add(egui::TextEdit::singleline(&mut p.host).hint_text("예: 192.168.0.10 또는 nas.example.com").desired_width(280.0)).changed();
                    ui.end_row();

                    if p.protocol != Protocol::Smb {
                        ui.label("포트");
                        changed |= ui.add(egui::DragValue::new(&mut p.port).range(1..=65535)).changed();
                        ui.end_row();
                    }

                    ui.label("사용자");
                    changed |= ui.add(egui::TextEdit::singleline(&mut p.user).desired_width(280.0)).changed();
                    ui.end_row();

                    if p.protocol == Protocol::Sftp {
                        ui.label("인증 방식");
                        ui.horizontal(|ui| {
                            changed |= ui.radio_value(&mut p.use_key, false, "비밀번호").changed();
                            changed |= ui.radio_value(&mut p.use_key, true, "키 파일").changed();
                        });
                        ui.end_row();
                    }

                    if p.protocol == Protocol::Sftp && p.use_key {
                        ui.label("키 파일");
                        ui.horizontal(|ui| {
                            changed |= ui.add(egui::TextEdit::singleline(&mut p.key_file).desired_width(220.0)).changed();
                            if ui.button("찾기...").clicked() {
                                if let Some(f) = rfd::FileDialog::new().pick_file() {
                                    p.key_file = f.to_string_lossy().to_string();
                                    changed = true;
                                }
                            }
                        });
                        ui.end_row();
                        ui.label("키 암호");
                        Self::secret_field(ui, &mut d.keypass, &mut d.clear_keypass, has_kp, "암호가 없으면 비워 두세요");
                        ui.end_row();
                    } else {
                        ui.label("비밀번호");
                        Self::secret_field(ui, &mut d.pw, &mut d.clear_pw, has_pw, "Windows 자격 증명 관리자에 저장됩니다");
                        ui.end_row();
                    }

                    match p.protocol {
                        Protocol::Smb => {
                            ui.label("공유 이름");
                            changed |= ui.add(egui::TextEdit::singleline(&mut p.path).hint_text("예: home 또는 video").desired_width(280.0)).changed();
                            ui.end_row();
                        }
                        Protocol::WebDav => {
                            ui.label("연결 방식");
                            changed |= ui.checkbox(&mut p.https, "HTTPS 사용 (권장)").changed();
                            ui.end_row();
                            ui.label("경로");
                            changed |= ui.add(egui::TextEdit::singleline(&mut p.path).hint_text("비워 두면 최상위").desired_width(280.0)).changed();
                            ui.end_row();
                            ui.label("인증서");
                            changed |= ui.checkbox(&mut p.skip_cert_check, "인증서 검증 건너뛰기 (자체 서명 인증서)").changed();
                            ui.end_row();
                        }
                        Protocol::Ftp => {
                            ui.label("암호화");
                            changed |= ui.checkbox(&mut p.ftps, "FTPS(TLS) 사용 (권장)").changed();
                            ui.end_row();
                            ui.label("시작 경로");
                            changed |= ui.add(egui::TextEdit::singleline(&mut p.path).hint_text("비워 두면 홈").desired_width(280.0)).changed();
                            ui.end_row();
                            if p.ftps {
                                ui.label("인증서");
                                changed |= ui.checkbox(&mut p.skip_cert_check, "인증서 검증 건너뛰기").changed();
                                ui.end_row();
                            }
                        }
                        Protocol::Sftp => {
                            ui.label("시작 경로");
                            changed |= ui.add(egui::TextEdit::singleline(&mut p.path).hint_text("예: /volume1/home (비워 두면 홈)").desired_width(280.0)).changed();
                            ui.end_row();
                        }
                    }

                    ui.label("드라이브 문자");
                    let cur = if p.drive.is_empty() { "자동".to_string() } else { format!("{}:", p.drive.to_uppercase()) };
                    egui::ComboBox::from_id_salt("drive").selected_text(cur).show_ui(ui, |ui| {
                        changed |= ui.selectable_value(&mut p.drive, String::new(), "자동").changed();
                        for c in 'D'..='Z' {
                            let owner = taken.iter().find(|(l, _)| *l == c.to_string()).map(|(_, n)| n.clone());
                            let label = match &owner {
                                Some(n) => format!("{c}:  ({n} 사용 중)"),
                                None => format!("{c}:"),
                            };
                            let selected = p.drive.eq_ignore_ascii_case(&c.to_string());
                            if ui.add_enabled(owner.is_none(), egui::Button::selectable(selected, label)).clicked() {
                                p.drive = c.to_string();
                                changed = true;
                                ui.close();
                            }
                        }
                    });
                    if let Some((_, n)) = taken.iter().find(|(l, _)| *l == p.drive.trim().to_uppercase()) {
                        ui.end_row();
                        ui.label("");
                        ui.colored_label(RED, format!("이 드라이브 문자는 '{n}' 프로필도 쓰고 있습니다. 다른 문자를 고르세요."));
                    }
                    ui.end_row();

                    if p.protocol != Protocol::Smb {
                        ui.label("캐시 크기");
                        ui.horizontal(|ui| {
                            changed |= ui.add(egui::DragValue::new(&mut p.cache_gb).range(1..=config::MAX_CACHE_GB).suffix(" GB")).changed();
                            ui.label(RichText::new(format!("(1~{} GB)", config::MAX_CACHE_GB)).weak());
                        });
                        ui.end_row();

                        ui.label("표시 용량");
                        ui.horizontal(|ui| {
                            let mut tb = p.disk_tb;
                            let r = ui.add(egui::DragValue::new(&mut tb).range(0.0..=config::MAX_DISK_TB).speed(0.1).max_decimals(1).custom_formatter(|v, _| if v <= 0.0 { "자동".to_string() } else { format!("{v:.1} TB") }));
                            if r.changed() {
                                p.disk_tb = tb;
                                changed = true;
                            }
                            ui.label(RichText::new("탐색기에 보이는 전체 용량 (0 = 자동)").weak());
                        });
                        ui.end_row();
                    }

                    ui.label("자동 연결");
                    changed |= ui.checkbox(&mut p.auto_connect, "프로그램이 시작되면 자동으로 연결").changed();
                    ui.end_row();

                    ui.label("메모");
                    changed |= ui
                        .add(egui::TextEdit::multiline(&mut p.memo).desired_rows(3).desired_width(380.0).hint_text("예: 회사 안에서만 접속됨, 사무실 NAS"))
                        .changed();
                    ui.end_row();
                });
            });

            if p.protocol != Protocol::Smb {
                ui.label(RichText::new("참고: WebDAV/FTP 서버는 사용량을 알려 주지 않아 '사용 가능'이 전체 용량과 같게 보입니다. (SMB는 실제 값이 표시됩니다)").weak());
            }
            // 경고
            if p.protocol == Protocol::Ftp && !p.ftps {
                ui.colored_label(RED, "경고: 일반 FTP는 비밀번호와 파일이 암호화되지 않고 전송됩니다.");
            }
            if p.protocol == Protocol::WebDav && !p.https {
                ui.colored_label(RED, "경고: HTTP는 비밀번호와 파일이 암호화되지 않고 전송됩니다.");
            }
            if p.skip_cert_check && matches!(p.protocol, Protocol::WebDav | Protocol::Ftp) {
                ui.colored_label(YELLOW, "주의: 인증서 검증을 건너뛰면 가짜 서버에 접속해도 알 수 없습니다. 신뢰하는 네트워크에서만 쓰세요.");
            }
        }

        if locked {
            ui.add_space(4.0);
            ui.label(RichText::new("연결 중에는 설정을 바꿀 수 없습니다. 먼저 연결을 해제해 주세요.").color(YELLOW));
        }
        let _ = changed;
        self.draft = Some(d);
    }

    /// 비밀번호 입력 칸. 저장된 값이 있으면 [지우기]도 보여 준다(적용해야 실제로 지워진다).
    fn secret_field(ui: &mut egui::Ui, text: &mut String, clear: &mut bool, saved: bool, empty_hint: &str) {
        ui.horizontal(|ui| {
            let hint = match (saved, *clear) {
                (true, true) => "[적용]하면 저장된 값을 지웁니다",
                (true, false) => "저장됨 (바꾸려면 입력)",
                _ => empty_hint,
            };
            if ui.add(egui::TextEdit::singleline(text).password(true).hint_text(hint).desired_width(280.0)).changed() {
                *clear = false;
            }
            if saved {
                if *clear {
                    if ui.button("지우기 취소").clicked() {
                        *clear = false;
                    }
                } else if ui.button("지우기").clicked() {
                    text.clear();
                    *clear = true;
                }
            }
        });
    }

    /// 다른 프로필이 지정한 드라이브 문자(대문자) -> 프로필 이름
    fn taken_drives(&self, my_id: &str) -> Vec<(String, String)> {
        self.cfg
            .profiles
            .iter()
            .filter(|q| q.id != my_id && !q.drive.trim().is_empty())
            .map(|q| (q.drive.trim().to_uppercase(), if q.name.is_empty() { "(이름 없음)".to_string() } else { q.name.clone() }))
            .collect()
    }

    /// 설정 팝업 맨 아래 [적용] [취소] [삭제]
    fn ui_form_buttons(&mut self, ui: &mut egui::Ui) {
        let Some(d) = self.draft.as_ref() else { return };
        let id = d.p.id.clone();
        let locked = Self::is_locked(&self.mgr.status_of(&id).0);
        let drive = d.p.drive.trim().to_uppercase();
        let dup = !drive.is_empty() && self.taken_drives(&id).iter().any(|(l, _)| *l == drive);
        let changed = d.changed();
        let is_new = d.is_new;
        let mut do_apply = false;
        let mut do_cancel = false;
        let mut do_delete = false;
        ui.separator();
        ui.horizontal(|ui| {
            if ui.add_enabled(changed && !locked && !dup, egui::Button::new(RichText::new("  적용  ").strong())).clicked() {
                do_apply = true;
            }
            if ui.button("  취소  ").clicked() {
                do_cancel = true;
            }
            if !is_new {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add_enabled(!locked, egui::Button::new("이 프로필 삭제")).clicked() {
                        do_delete = true;
                    }
                });
            }
        });
        if dup {
            ui.colored_label(RED, "드라이브 문자가 다른 프로필과 겹쳐서 적용할 수 없습니다.");
        } else if !changed {
            ui.label(RichText::new("변경한 내용이 없습니다.").weak());
        } else {
            ui.label(RichText::new("[적용]을 눌러야 저장됩니다.").weak());
        }
        if do_apply {
            self.apply_draft();
        } else if do_cancel {
            if changed && !is_new {
                self.confirm_discard = true;
            } else {
                self.discard_draft();
            }
        } else if do_delete {
            self.sel = self.cfg.profiles.iter().position(|q| q.id == id);
            // 새 칸에 받아서, 앞서 열었던 확인 창의 늦은 결과가 섞이지 않게 한다
            self.delete_info = Arc::default();
            let (slot, ctx) = (self.delete_info.clone(), self.ctx.clone());
            std::thread::spawn(move || {
                let info = cache::info(&id);
                *slot.lock().unwrap() = Some(info);
                ctx.request_repaint();
            });
            self.confirm_delete = true;
        }
    }

    // -------------------------------------------------------------- 프로필 목록
    /// 끌어서 순서를 바꾸는 손잡이(줄 3개)
    fn drag_handle(ui: &mut egui::Ui, height: f32, active: bool) -> egui::Response {
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(26.0, height), egui::Sense::drag());
        let resp = resp.on_hover_cursor(egui::CursorIcon::Grab).on_hover_text("끌어서 순서 바꾸기");
        let col = if active || resp.hovered() { ui.visuals().strong_text_color() } else { ui.visuals().weak_text_color() };
        for k in -1..=1 {
            let y = rect.center().y + k as f32 * 6.0;
            ui.painter().line_segment([egui::pos2(rect.left() + 5.0, y), egui::pos2(rect.right() - 5.0, y)], egui::Stroke::new(2.0, col));
        }
        resp
    }

    /// 접속 프로필 목록(그룹별 제목 + 카드). 사용자의 동작은 돌려주고, 처리는 handle_list_actions 가 한다.
    fn ui_profiles(&mut self, ui: &mut egui::Ui) -> ListActions {
        let mut a = ListActions::default();
        let drag_now = self.drag.clone();
        let statuses: Vec<(Status, Option<char>)> = self.cfg.profiles.iter().map(|p| self.mgr.status_of(&p.id)).collect();
        let is_active = |s: &Status| !s.is_free() && !matches!(s, Status::Closing(_));
        let any_free = statuses.iter().any(|(s, _)| s.is_free());
        let any_active = statuses.iter().any(|(s, _)| is_active(s));
        let secs = config::sections(&self.cfg.profiles);

        ui.horizontal(|ui| {
            ui.label(RichText::new("접속 프로필").strong().size(16.0));
            if ui.button("+ 추가").clicked() {
                a.add = true;
            }
            ui.separator();
            if ui.add_enabled(any_free, egui::Button::new("모두 연결")).on_hover_text("서버가 응답하는 프로필만 연결합니다. 응답이 없으면 건너뜁니다.").clicked() {
                a.connect_checked = (0..self.cfg.profiles.len()).filter(|&i| statuses[i].0.is_free()).collect();
            }
            if ui.add_enabled(any_active, egui::Button::new("모두 해제")).on_hover_text("연결된 프로필을 모두 해제합니다 (업로드가 남아 있으면 끝날 때까지 기다립니다)").clicked() {
                a.disconnect_ids = (0..self.cfg.profiles.len()).filter(|&i| is_active(&statuses[i].0)).map(|i| self.cfg.profiles[i].id.clone()).collect();
            }
        });
        ui.separator();
        if self.cfg.profiles.is_empty() {
            ui.add_space(30.0);
            ui.label("위의 [+ 추가]를 눌러 NAS 접속 프로필을 만드세요.");
        }

        let mut card_rects: Vec<(usize, egui::Rect)> = Vec::new(); // (묶음 번호, 카드 영역)
        let mut group_rects: Vec<(String, egui::Rect)> = Vec::new(); // 이름 있는 그룹의 제목~마지막 카드 영역
        egui::ScrollArea::vertical().show(ui, |ui| {
            for (si, sec) in secs.iter().enumerate() {
                if sec.idxs.is_empty() {
                    continue;
                }
                let named = si > 0;
                let collapsed = named && self.cfg.collapsed_groups.contains(&sec.group);
                let mut block: Option<egui::Rect> = None;
                if named {
                    let members_free = sec.idxs.iter().any(|&i| statuses[i].0.is_free());
                    let members_active = sec.idxs.iter().any(|&i| is_active(&statuses[i].0));
                    let head = ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 30.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        // 접기/펴기 삼각형
                        let (r, resp) = ui.allocate_exact_size(egui::vec2(22.0, 24.0), egui::Sense::click());
                        let c = r.center();
                        let col = ui.visuals().strong_text_color();
                        let pts = if collapsed {
                            vec![egui::pos2(c.x - 3.0, c.y - 6.0), egui::pos2(c.x - 3.0, c.y + 6.0), egui::pos2(c.x + 5.0, c.y)]
                        } else {
                            vec![egui::pos2(c.x - 6.0, c.y - 3.0), egui::pos2(c.x + 6.0, c.y - 3.0), egui::pos2(c.x, c.y + 5.0)]
                        };
                        ui.painter().add(egui::Shape::convex_polygon(pts, col, egui::Stroke::NONE));
                        if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                            a.toggle_group = Some(sec.group.clone());
                        }
                        ui.label(RichText::new(format!("{}  ({})", sec.group, sec.idxs.len())).strong().size(15.0));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let h = Self::drag_handle(ui, 28.0, drag_now == Some(DragItem::Group(sec.group.clone())));
                            if h.drag_started() {
                                a.drag_started = Some(DragItem::Group(sec.group.clone()));
                            }
                            if h.drag_stopped() {
                                a.drag_stopped = true;
                            }
                            if ui.add_enabled(members_active, egui::Button::new("그룹 해제")).clicked() {
                                a.disconnect_ids = sec.idxs.iter().filter(|&&i| is_active(&statuses[i].0)).map(|&i| self.cfg.profiles[i].id.clone()).collect();
                            }
                            if ui.add_enabled(members_free, egui::Button::new("그룹 연결")).on_hover_text("서버가 응답하는 프로필만 연결합니다. 응답이 없으면 건너뜁니다.").clicked() {
                                a.connect_checked = sec.idxs.iter().copied().filter(|&i| statuses[i].0.is_free()).collect();
                            }
                        });
                    });
                    block = Some(head.response.rect);
                }
                if !collapsed {
                    for &i in &sec.idxs {
                        let p = &self.cfg.profiles[i];
                        let (st, d) = &statuses[i];
                        let (st, d) = (st.clone(), *d);
                        let card = ui.horizontal(|ui| {
                            if named {
                                ui.add_space(18.0);
                            }
                            egui::Frame::group(ui.style()).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("●").color(Self::status_color(&st)).size(18.0));
                                    ui.vertical(|ui| {
                                        let name = if p.name.is_empty() { "(이름 없음)" } else { &p.name };
                                        ui.label(RichText::new(format!("{name}  [{}]", p.protocol.label())).strong().size(15.0));
                                        ui.label(RichText::new(Self::status_text(&st, d)).weak());
                                    });
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        let h = Self::drag_handle(ui, 40.0, drag_now == Some(DragItem::Card(p.id.clone())));
                                        if h.drag_started() {
                                            a.drag_started = Some(DragItem::Card(p.id.clone()));
                                        }
                                        if h.drag_stopped() {
                                            a.drag_stopped = true;
                                        }
                                        if ui.button("설정").clicked() {
                                            a.settings = Some(i);
                                        }
                                        match &st {
                                            Status::Closing(_) => {
                                                if ui.button("기다리지 않고 해제").on_hover_text("올라가지 않은 파일은 이 PC에 남고, 같은 설정으로 다시 연결하면 이어서 올립니다").clicked() {
                                                    a.force = Some(p.id.clone());
                                                }
                                                ui.spinner();
                                            }
                                            Status::Connected | Status::Retrying(_) | Status::Connecting | Status::WaitingNetwork(_) | Status::AwaitingTrust(_) => {
                                                if ui.add(egui::Button::new(RichText::new("연결 해제").strong())).clicked() {
                                                    a.disconnect = Some(p.id.clone());
                                                }
                                                if matches!(st, Status::Connecting | Status::WaitingNetwork(_)) {
                                                    ui.spinner();
                                                }
                                            }
                                            _ => {
                                                if ui.add(egui::Button::new(RichText::new("연결").strong())).clicked() {
                                                    a.connect = Some(i);
                                                }
                                            }
                                        }
                                        if let (Status::Connected, Some(d)) = (&st, d) {
                                            if ui.button("탐색기에서 열기").clicked() {
                                                let _ = std::process::Command::new(setup::explorer_exe()).arg(format!("{d}:\\")).spawn();
                                            }
                                        }
                                    });
                                });
                                if let Status::Error(e) = &st {
                                    ui.colored_label(RED, e);
                                }
                            });
                        });
                        let r = card.response.rect;
                        card_rects.push((si, r));
                        block = Some(block.map(|b| b.union(r)).unwrap_or(r));
                    }
                }
                if named {
                    if let Some(b) = block {
                        group_rects.push((sec.group.clone(), b));
                    }
                }
            }
        });

        // 끄는 동안: 놓을 위치에 줄을 그리고, 놓으면 이동 (카드는 같은 그룹 안에서, 그룹은 그룹끼리)
        if let Some(item) = drag_now.clone().or(a.drag_started.clone()) {
            if let Some(ptr) = ui.ctx().pointer_latest_pos() {
                let rects: Vec<egui::Rect> = match &item {
                    DragItem::Card(id) => {
                        let sec = secs.iter().position(|s| s.idxs.iter().any(|&i| self.cfg.profiles[i].id == *id));
                        card_rects.iter().filter(|(si, _)| Some(*si) == sec).map(|(_, r)| *r).collect()
                    }
                    DragItem::Group(_) => group_rects.iter().map(|(_, r)| *r).collect(),
                };
                if !rects.is_empty() {
                    let ins = rects.iter().filter(|r| r.center().y < ptr.y).count();
                    let line_y = if ins == 0 { rects[0].top() - 3.0 } else { rects[ins - 1].bottom() + 3.0 };
                    ui.painter().line_segment(
                        [egui::pos2(rects[0].left(), line_y), egui::pos2(rects[0].right(), line_y)],
                        egui::Stroke::new(3.0, egui::Color32::from_rgb(70, 140, 255)),
                    );
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                    ui.ctx().request_repaint();
                    if a.drag_stopped {
                        match item {
                            DragItem::Card(id) => a.move_card = Some((id, ins)),
                            DragItem::Group(g) => a.move_group = Some((g, ins)),
                        }
                    }
                }
            }
        }
        a
    }

    fn handle_list_actions(&mut self, a: ListActions) {
        if a.drag_started.is_some() {
            self.drag = a.drag_started.clone();
        }
        if a.drag_stopped {
            self.drag = None;
        }
        if let Some((id, ins)) = &a.move_card {
            config::reorder_in_group(&mut self.cfg.profiles, id, *ins);
            self.save();
        }
        if let Some((g, ins)) = &a.move_group {
            config::reorder_groups(&mut self.cfg.profiles, g, *ins);
            self.save();
        }
        if let Some(g) = &a.toggle_group {
            if let Some(pos) = self.cfg.collapsed_groups.iter().position(|x| x == g) {
                self.cfg.collapsed_groups.remove(pos);
            } else {
                self.cfg.collapsed_groups.push(g.clone());
            }
            self.save();
        }
        if a.add {
            self.draft = Some(Draft::new(Profile::default(), true));
            self.show_settings = true;
            self.confirm_discard = false;
        }
        if let Some(i) = a.settings {
            if let Some(p) = self.cfg.profiles.get(i).cloned() {
                self.draft = Some(Draft::new(p, false));
                self.cred_cache = None;
                self.show_settings = true;
                self.confirm_discard = false;
            }
        }
        if let Some(i) = a.connect {
            if let Some(p) = self.cfg.profiles.get(i).cloned() {
                self.mgr.connect(p, false);
            }
        }
        if let Some(id) = &a.disconnect {
            self.mgr.disconnect(id);
        }
        if let Some(id) = &a.force {
            self.mgr.force_disconnect(id);
        }
        for i in &a.connect_checked {
            if let Some(p) = self.cfg.profiles.get(*i).cloned() {
                self.mgr.connect_checked(p);
            }
        }
        for id in &a.disconnect_ids {
            self.mgr.disconnect(id);
        }
    }

    // -------------------------------------------------------------- 캐시 관리
    /// 연결 중/재시도/해제 중이면 캐시를 건드리면 안 된다
    fn is_locked(s: &Status) -> bool {
        !s.is_free()
    }

    /// 캐시를 (필요하면 비우고) 다시 검사한다. 결과는 poll_cache_job 이 받는다.
    fn refresh_cache_rows(&mut self) {
        self.start_cache_job(vec![]);
    }

    fn start_cache_job(&mut self, actions: Vec<CacheAction>) {
        self.cache_job.lock().unwrap().running += 1;
        let (job, mgr, ctx) = (self.cache_job.clone(), self.mgr.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let mut errors = vec![];
            for a in actions {
                let (id, force) = match a {
                    CacheAction::ClearIfUploaded(id) => (id, false),
                    CacheAction::Clear(id) => (id, true),
                };
                // 목록을 본 뒤에 상태가 바뀌었을 수 있으므로 지우기 직전에 다시 확인한다
                let r = mgr.with_unmounted(&id, || {
                    if !force && cache::info(&id).dirty > 0 {
                        return Err("NAS로 올라가지 않은 파일이 있어 캐시를 비우지 않았습니다.".to_string());
                    }
                    cache::clear(&id)
                });
                match r {
                    Some(Ok(())) => {}
                    Some(Err(e)) => errors.push(e),
                    None => errors.push("연결 중인 프로필의 캐시는 비울 수 없습니다.".into()),
                }
            }
            let rows = cache::all_ids().into_iter().map(|id| { let i = cache::info(&id); (id, i) }).collect();
            let mut j = job.lock().unwrap();
            j.running -= 1;
            j.rows = Some(rows);
            j.errors.extend(errors);
            ctx.request_repaint();
        });
    }

    /// 끝난 캐시 작업의 결과를 화면에 반영한다. 아직 도는 작업이 있으면 true.
    fn poll_cache_job(&mut self) -> bool {
        let mut j = self.cache_job.lock().unwrap();
        if let Some(rows) = j.rows.take() {
            self.cache_rows = rows;
        }
        if let Some(e) = j.errors.pop() {
            j.errors.clear();
            self.notice = e;
        }
        j.running > 0
    }

    fn ui_cache_window(&mut self, ctx: &egui::Context) {
        let working = self.poll_cache_job();
        if !self.show_cache {
            return;
        }
        let mut open = true;
        let mut actions: Vec<CacheAction> = vec![];
        let mut ask: Option<(String, CacheInfo)> = None;
        let mut refresh = false;
        let rows = self.cache_rows.clone();
        let total: u64 = rows.iter().map(|(_, i)| i.bytes).sum();
        let name_of = |id: &str| self.cfg.profiles.iter().find(|p| p.id == id).map(|p| p.name.clone());
        let locked_of = |id: &str| self.cfg.profiles.iter().any(|p| p.id == id && Self::is_locked(&self.mgr.status_of(id).0));
        egui::Window::new("캐시 관리").open(&mut open).default_size([560.0, 300.0]).show(ctx, |ui| {
            ui.label("WebDAV/FTP/SFTP 마운트가 PC에 임시로 보관하는 파일입니다. 지워도 NAS의 원본은 그대로입니다.");
            ui.label(RichText::new("연결이 해제된 프로필만 정리할 수 있습니다.").weak());
            ui.add_space(4.0);
            if working {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("캐시를 확인하는 중...");
                });
            } else if rows.is_empty() {
                ui.label("정리할 캐시가 없습니다.");
            }
            egui::Grid::new("cache_grid").num_columns(4).spacing([14.0, 8.0]).show(ui, |ui| {
                for (id, info) in &rows {
                    let known = name_of(id);
                    ui.label(match &known {
                        Some(n) => n.clone(),
                        None => format!("(삭제된 프로필 {})", &id[..id.len().min(8)]),
                    });
                    ui.label(cache::fmt_size(info.bytes));
                    if info.dirty > 0 {
                        ui.colored_label(RED, format!("미업로드 {}개", info.dirty));
                    } else {
                        ui.label("");
                    }
                    let locked = locked_of(id);
                    ui.horizontal(|ui| {
                        if ui.add_enabled(!locked && !working, egui::Button::new("비우기")).clicked() {
                            if info.dirty > 0 {
                                ask = Some((id.clone(), info.clone()));
                            } else {
                                actions.push(CacheAction::ClearIfUploaded(id.clone()));
                            }
                        }
                        if ui.button("폴더 열기").clicked() {
                            if let Some(f) = cache::folder(id) {
                                let _ = std::process::Command::new(setup::explorer_exe()).arg(f).spawn();
                            }
                        }
                        if locked {
                            ui.label(RichText::new("먼저 연결을 해제해 주세요").color(YELLOW));
                        }
                    });
                    ui.end_row();
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(format!("전체 {}", cache::fmt_size(total)));
                if ui.button("새로고침").clicked() {
                    refresh = true;
                }
                if ui.add_enabled(!rows.is_empty() && !working, egui::Button::new("안전하게 전체 비우기")).on_hover_text("연결이 해제됐고 미업로드 파일이 없는 캐시만 지웁니다").clicked() {
                    for (id, info) in &rows {
                        if info.dirty == 0 && !locked_of(id) {
                            actions.push(CacheAction::ClearIfUploaded(id.clone()));
                        }
                    }
                }
            });
        });
        self.show_cache = open;
        if ask.is_some() {
            self.confirm_clear = ask;
        }
        if let Some((id, info)) = self.confirm_clear.clone() {
            egui::Window::new("미업로드 파일이 있습니다").collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
                ui.colored_label(RED, format!("NAS로 올라가지 않은 파일 {}개가 이 캐시에 있습니다. 지우면 영구히 사라집니다.", info.dirty));
                ui.label("먼저 같은 프로필로 연결해 업로드가 끝나게 하거나, [폴더 열기]에서 필요한 파일을 복사한 뒤 비우세요.");
                ui.horizontal(|ui| {
                    if ui.button("그래도 비우기").clicked() {
                        actions.push(CacheAction::Clear(id.clone()));
                        self.confirm_clear = None;
                    }
                    if ui.button("취소").clicked() {
                        self.confirm_clear = None;
                    }
                });
            });
        }
        if refresh || !actions.is_empty() {
            self.start_cache_job(actions);
        }
    }

    /// 열린 파일 때문에 SMB 를 해제하지 못했을 때
    fn ui_busy_smb(&mut self, ctx: &egui::Context) {
        let Some(id) = self.mgr.busy_smb() else { return };
        let name = self.cfg.profiles.iter().find(|p| p.id == id).map(|p| p.name.clone()).unwrap_or_default();
        egui::Window::new("열린 파일이 있습니다").collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
            ui.set_max_width(480.0);
            ui.label(format!("'{name}' 드라이브의 파일이나 폴더를 다른 프로그램이 쓰고 있어 해제하지 않았습니다."));
            ui.label("파일을 저장하고 닫은 뒤 다시 시도하세요. 강제로 해제하면 저장하지 않은 내용이 사라질 수 있습니다.");
            ui.horizontal(|ui| {
                if ui.button("다시 시도").clicked() {
                    self.mgr.disconnect(&id);
                }
                if ui.button("강제로 해제").clicked() {
                    self.mgr.force_disconnect(&id);
                }
                if ui.button("취소").clicked() {
                    self.mgr.dismiss_busy_smb(&id);
                    self.mgr.cancel_quit();
                }
            });
        });
    }

    /// 종료를 눌렀지만 아직 해제가 끝나지 않았을 때 위쪽에 보이는 안내
    fn ui_quitting(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.spinner();
            ui.colored_label(YELLOW, "종료하는 중입니다. 남은 업로드가 끝나면 자동으로 종료합니다.");
            if ui.button("기다리지 않고 종료").on_hover_text("올라가지 않은 파일은 이 PC에 남고, 다음에 연결하면 이어서 올립니다").clicked() {
                self.mgr.force_quit();
            }
            if ui.button("종료 취소").clicked() {
                self.mgr.cancel_quit();
            }
        });
    }

    // -------------------------------------------------------------- 서버 지문 확인
    fn ui_trust_dialog(&mut self, ctx: &egui::Context) {
        let pending: Vec<(String, String, Vec<(String, String)>)> = self
            .cfg
            .profiles
            .iter()
            .filter_map(|p| match self.mgr.status_of(&p.id).0 {
                Status::AwaitingTrust(k) => Some((p.id.clone(), format!("{} ({}:{})", p.name, p.host, p.port), k)),
                _ => None,
            })
            .collect();
        for (id, title, keys) in pending {
            egui::Window::new(format!("서버 지문 확인##{id}")).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
                ui.label(format!("{title} 에 처음 접속합니다."));
                ui.label("아래 지문이 NAS 관리 화면(또는 관리자에게 받은 값)과 일치하는지 확인하세요.");
                ui.add_space(4.0);
                for (t, f) in &keys {
                    ui.label(RichText::new(format!("{t}\n{f}")).monospace());
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("신뢰하고 연결").clicked() {
                        self.mgr.trust_and_connect(&id);
                    }
                    if ui.button("취소").clicked() {
                        self.mgr.reject_trust(&id);
                    }
                });
            });
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        ctx.request_repaint_after(Duration::from_millis(600));

        // 트레이로 시작(--tray): eframe 이 첫 프레임 뒤에 창을 보이게 하므로, 시작 후 몇 초간 계속 숨긴다
        if let Some(t0) = self.start_hidden {
            if tray::TRAY_OK.load(std::sync::atomic::Ordering::SeqCst) {
                tray::hide_main_window();
            }
            if t0.elapsed() > Duration::from_millis(2500) {
                self.start_hidden = None;
            } else {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }

        // 닫기 버튼: 트레이가 살아 있으면 창만 숨기고, 없으면 해제가 끝난 뒤 종료한다
        if ctx.input(|i| i.viewport().close_requested()) {
            if tray::TRAY_OK.load(std::sync::atomic::Ordering::SeqCst) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                tray::hide_main_window();
            } else {
                self.mgr.begin_quit();
                if !self.mgr.quit_ready() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                }
            }
        }
        if self.mgr.quit_ready() {
            std::process::exit(0);
        }

        egui::Panel::top("ready").show(ui, |ui| {
            ui.add_space(4.0);
            if self.mgr.is_quitting() {
                self.ui_quitting(ui);
            }
            self.ui_ready(ui);
            ui.add_space(4.0);
        });

        egui::Panel::bottom("bottom").show(ui, |ui| {
            ui.add_space(3.0);
            ui.horizontal(|ui| {
                let mut start = self.cfg.start_with_windows;
                if ui.checkbox(&mut start, "Windows 시작 시 자동 실행 (트레이로 시작)").changed() {
                    match set_autostart(start) {
                        Ok(()) => {
                            self.cfg.start_with_windows = start;
                            self.save();
                        }
                        Err(e) => self.notice = e,
                    }
                }
                if ui.button("로그 보기").clicked() {
                    self.show_log = !self.show_log;
                }
                if ui.button("캐시 관리").clicked() {
                    self.show_cache = !self.show_cache;
                    self.refresh_cache_rows();
                }
                if !self.notice.is_empty() {
                    ui.colored_label(RED, self.notice.clone());
                    if ui.small_button("지우기").clicked() {
                        self.notice.clear();
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(concat!("NASConnect v", env!("CARGO_PKG_VERSION"), " · fox")).weak());
                });
            });
            ui.add_space(3.0);
        });

        if self.config_alert.is_none() {
            let alerts = self.mgr.take_alerts();
            if !alerts.is_empty() {
                self.config_alert = Some(alerts.join("\n\n"));
            }
        }
        self.ui_config_alert(&ctx);
        self.ui_busy_smb(&ctx);

        let modal_open = self.show_settings || self.config_alert.is_some();
        let mut actions = ListActions::default();
        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_enabled_ui(!modal_open, |ui| {
                actions = self.ui_profiles(ui);
            });
        });
        self.handle_list_actions(actions);

        // 설정 팝업 (편집 내용은 [적용]을 눌러야 저장된다)
        if self.show_settings {
            if self.draft.is_none() {
                self.show_settings = false;
            } else {
                let mut open = true;
                let title = {
                    let d = self.draft.as_ref().unwrap();
                    let n = &d.p.name;
                    if d.is_new { "새 프로필".to_string() } else { format!("프로필 설정 - {}", if n.is_empty() { "(이름 없음)" } else { n }) }
                };
                #[allow(deprecated)]
                let win = egui::Window::new(title).id(egui::Id::new("settings_popup")).open(&mut open).collapsible(false).default_size([540.0, 640.0]).pivot(egui::Align2::CENTER_CENTER).default_pos(ctx.content_rect().center());
                win.show(&ctx, |ui| {
                    let h = (ui.available_height() - 76.0).max(120.0);
                    egui::ScrollArea::vertical().max_height(h).show(ui, |ui| self.ui_form(ui));
                    self.ui_form_buttons(ui);
                });
                if !open {
                    // X 버튼: 고친 내용이 있으면 한 번 확인
                    if self.draft.as_ref().map(|d| d.changed() && !d.is_new).unwrap_or(false) {
                        self.confirm_discard = true;
                    } else {
                        self.discard_draft();
                    }
                }
            }
        }
        if self.confirm_discard {
            egui::Window::new("변경 사항을 버릴까요?").collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(&ctx, |ui| {
                ui.label("[적용]을 누르지 않은 변경 내용이 사라집니다.");
                ui.horizontal(|ui| {
                    if ui.button("버리기").clicked() {
                        self.discard_draft();
                    }
                    if ui.button("계속 편집").clicked() {
                        self.confirm_discard = false;
                    }
                });
            });
        }

        self.ui_trust_dialog(&ctx);

        if self.confirm_delete {
            if let Some(i) = self.sel.filter(|i| *i < self.cfg.profiles.len()) {
                let name = self.cfg.profiles[i].name.clone();
                let id = self.cfg.profiles[i].id.clone();
                let locked = Self::is_locked(&self.mgr.status_of(&id).0);
                let info = self.delete_info.lock().unwrap().clone();
                let checking = info.is_none();
                let info = info.unwrap_or_default();
                egui::Window::new("프로필 삭제").collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(&ctx, |ui| {
                    ui.label(format!("'{name}' 프로필과 저장된 비밀번호를 삭제할까요?"));
                    if checking {
                        ui.label("캐시에 올라가지 않은 파일이 있는지 확인하는 중...");
                    }
                    if info.bytes > 0 {
                        ui.label(format!("이 프로필의 캐시({})도 함께 삭제됩니다.", cache::fmt_size(info.bytes)));
                    }
                    if info.dirty > 0 {
                        ui.colored_label(RED, format!("경고: NAS로 올라가지 않은 파일 {}개가 캐시에 남아 있습니다. 삭제하면 영구히 사라집니다.\n먼저 이 프로필로 연결해 업로드가 끝난 뒤 삭제하는 것을 권합니다.", info.dirty));
                    }
                    if locked {
                        ui.colored_label(RED, "먼저 연결을 해제해 주세요.");
                    }
                    ui.horizontal(|ui| {
                        let label = if info.dirty > 0 { "그래도 삭제" } else { "삭제" };
                        if ui.add_enabled(!locked && !checking, egui::Button::new(label)).clicked() {
                            creds::delete(&creds::pw_key(&id));
                            creds::delete(&creds::keypass_key(&id));
                            let op = self.mgr.op_lock(&id);
                            let job = self.cache_job.clone();
                            let cache_id = id.clone();
                            std::thread::spawn(move || {
                                // 취소된 연결 시도가 아직 정리 중이면 기다린 뒤 지운다
                                let _guard = op.as_ref().map(|o| o.lock().unwrap_or_else(|e| e.into_inner()));
                                if let Err(e) = cache::clear(&cache_id) {
                                    job.lock().unwrap().errors.push(e);
                                }
                            });
                            self.cfg.profiles.remove(i);
                            self.sel = if self.cfg.profiles.is_empty() { None } else { Some(i.saturating_sub(1)) };
                            self.discard_draft();
                            self.save();
                            self.confirm_delete = false;
                        }
                        if ui.button("취소").clicked() {
                            self.confirm_delete = false;
                        }
                    });
                });
            } else {
                self.confirm_delete = false;
            }
        }

        self.ui_cache_window(&ctx);

        if self.show_log {
            let mut open = true;
            egui::Window::new("로그").open(&mut open).default_size([620.0, 320.0]).show(&ctx, |ui| {
                ui.horizontal(|ui| {
                    if ui.button("지우기").clicked() {
                        self.mgr.log.lock().unwrap().clear();
                    }
                    if ui.button("로그 폴더 열기").clicked() {
                        let _ = std::process::Command::new(setup::explorer_exe()).arg(config::logs_dir()).spawn();
                    }
                });
                egui::ScrollArea::vertical().stick_to_bottom(true).show(ui, |ui| {
                    for l in self.mgr.log.lock().unwrap().iter() {
                        ui.label(RichText::new(l).monospace().size(12.0));
                    }
                });
            });
            self.show_log = open;
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.mgr.disconnect_all();
    }
}

/// 등록된 자동 시작 경로의 exe 가 없어졌으면(폴더를 옮긴 경우) 지금 exe 로 고친다.
/// 아직 있는 다른 복사본의 등록은 건드리지 않는다.
fn repair_autostart() {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    let old: Option<String> = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Run")
        .and_then(|k| k.get_value("NASConnect"))
        .ok();
    let missing = old.as_deref().and_then(|v| v.split('"').nth(1)).is_some_and(|p| !std::path::Path::new(p).exists());
    if missing {
        let _ = set_autostart(true);
    }
}

/// Windows 시작 프로그램 등록/해제 (현재 사용자)
fn set_autostart(on: bool) -> Result<(), String> {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_WRITE};
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(r"Software\Microsoft\Windows\CurrentVersion\Run", KEY_WRITE)
        .map_err(|e| format!("시작 프로그램 설정 실패: {e}"))?;
    if on {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        key.set_value("NASConnect", &format!("\"{}\" --tray", exe.display())).map_err(|e| e.to_string())
    } else {
        match key.delete_value("NASConnect") {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::drop_index;

    /// 환경 변수(데이터 폴더)를 바꾸는 테스트들이 동시에 돌지 않도록 한다
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 화면 없이 한 프레임을 그린다. 텍스처는 올릴 곳이 없으므로 버린다(비우지 않으면 디버그 빌드에서 패닉).
    fn draw(ctx: &egui::Context, f: impl FnMut(&mut egui::Ui)) {
        ctx.run_ui(egui::RawInput::default(), f).textures_delta.clear();
    }

    #[test]
    fn broken_config_is_reported_and_kept_on_save() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("nc_ui_test4_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let data = base.join("data");
        std::fs::create_dir_all(&data).unwrap();
        unsafe {
            std::env::set_var("LOCALAPPDATA", base.join("local"));
            std::env::set_var("NASCONNECT_DATA_DIR", &data);
        }
        let broken = "{\"profiles\": [ 깨짐";
        std::fs::write(data.join("profiles.json"), broken).unwrap();
        let ctx = egui::Context::default();
        let mut app = App::new(ctx.clone(), Manager::new());
        assert!(app.load_failed && app.config_alert.is_some());
        draw(&ctx, |ui| app.ui_config_alert(ui.ctx()));
        assert_eq!(std::fs::read_to_string(data.join("profiles.json")).unwrap(), broken, "저장 전에는 원본 그대로");

        app.cfg.profiles.push(Profile::default());
        app.save();
        app.save(); // 두 번째 저장은 백업을 또 만들지 않는다
        assert_eq!(std::fs::read_to_string(data.join("profiles.json.bak")).unwrap(), broken);
        assert!(!data.join("profiles.json.bak2").exists());
        assert_eq!(config::load().unwrap().profiles.len(), 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cache_window_lists_rows_and_clear_works_headless() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("nc_ui_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let cache_root = base.join("local").join("NASConnect").join("cache");
        let dirty_meta = cache_root.join("pdirty/vfsMeta/NC");
        std::fs::create_dir_all(&dirty_meta).unwrap();
        std::fs::create_dir_all(cache_root.join("pclean/vfs/NC")).unwrap();
        std::fs::write(dirty_meta.join("a.bin"), "{\n\t\"Dirty\": true\n}\n").unwrap();
        std::fs::write(cache_root.join("pclean/vfs/NC/b.bin"), vec![0u8; 1024 * 1024]).unwrap();
        // 이 테스트 프로세스 안에서만 쓰는 격리 경로
        unsafe {
            std::env::set_var("LOCALAPPDATA", base.join("local"));
            std::env::set_var("NASCONNECT_DATA_DIR", base.join("data"));
        }
        let ctx = egui::Context::default();
        setup_fonts(&ctx);
        let mut app = App::new(ctx.clone(), Manager::new());
        app.show_cache = true;
        let wait = |app: &mut App| while app.poll_cache_job() { std::thread::sleep(Duration::from_millis(10)) };
        app.refresh_cache_rows();
        wait(&mut app);
        assert_eq!(app.cache_rows.len(), 2);
        let dirty = app.cache_rows.iter().find(|(id, _)| id == "pdirty").unwrap();
        assert_eq!(dirty.1.dirty, 1);
        let clean = app.cache_rows.iter().find(|(id, _)| id == "pclean").unwrap();
        assert!(clean.1.bytes >= 1024 * 1024 && clean.1.dirty == 0);
        // 프레임을 실제로 그려 본다(패닉 없이 그려져야 함). 고아 캐시이므로 비우기 버튼은 활성 상태
        for _ in 0..2 {
            draw(&ctx, |ui| app.ui_cache_window(ui.ctx()));
        }
        assert!(!App::is_locked(&Status::Idle) && !App::is_locked(&Status::Error("x".into())));
        assert!(App::is_locked(&Status::Connected) && App::is_locked(&Status::Retrying(1)) && App::is_locked(&Status::Closing(2)) && App::is_locked(&Status::Connecting));
        // 미업로드 파일이 있는 캐시는 '안전하게 비우기'로 지워지지 않는다
        app.start_cache_job(vec![CacheAction::ClearIfUploaded("pclean".into()), CacheAction::ClearIfUploaded("pdirty".into())]);
        wait(&mut app);
        assert!(app.notice.contains("올라가지 않은"));
        assert_eq!(app.cache_rows.len(), 1);
        assert!(cache_root.join("pdirty").exists() && !cache_root.join("pclean").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn drop_index_matches_visual_position() {
        // 목록 [A,B,C,D] 에서 A(0)를 C 앞(ins=2)에 놓으면 [B,A,C,D] -> 최종 위치 1
        assert_eq!(drop_index(0, 2), 1);
        // A를 맨 끝(ins=4)에 놓으면 최종 위치 3
        assert_eq!(drop_index(0, 4), 3);
        // A를 자기 바로 앞/뒤(ins=0 또는 1)에 놓으면 제자리
        assert_eq!(drop_index(0, 0), 0);
        assert_eq!(drop_index(0, 1), 0);
        // D(3)를 B 앞(ins=1)에 놓으면 최종 위치 1
        assert_eq!(drop_index(3, 1), 1);
        // D를 맨 끝(ins=4)에 놓으면 제자리
        assert_eq!(drop_index(3, 4), 3);
        // 실제로 옮겼을 때 결과 확인
        let mut v = vec!['A', 'B', 'C', 'D'];
        let x = v.remove(0);
        v.insert(drop_index(0, 3), x); // C와 D 사이
        assert_eq!(v, ['B', 'C', 'A', 'D']);
    }

    #[test]
    fn reorder_and_duplicate_drive_form_render() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("nc_ui_test2_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        unsafe {
            std::env::set_var("LOCALAPPDATA", base.join("local"));
            std::env::set_var("NASCONNECT_DATA_DIR", base.join("data"));
        }
        let ctx = egui::Context::default();
        setup_fonts(&ctx);
        let mut app = App::new(ctx.clone(), Manager::new());
        app.cfg.profiles.clear();
        for (n, d) in [("A", "J"), ("B", "J"), ("C", "K")] {
            let mut p = Profile::default();
            p.name = n.into();
            p.drive = d.into();
            app.cfg.profiles.push(p);
        }
        // 그룹이 섞인 목록(접힌 그룹 포함)을 그려도 패닉이 없고, 동작이 올바르게 처리된다
        app.cfg.profiles[0].group = "회사".into();
        app.cfg.profiles[1].group = "집".into();
        app.cfg.profiles[2].group = "회사".into();
        app.cfg.collapsed_groups = vec!["집".into()];
        for _ in 0..2 {
            draw(&ctx, |ui| {
                let _ = app.ui_profiles(ui);
            });
        }
        let id_c = app.cfg.profiles[2].id.clone();
        app.handle_list_actions(ListActions { move_card: Some((id_c, 0)), ..Default::default() });
        assert_eq!(app.cfg.profiles.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["C", "B", "A"], "회사 그룹 안에서만 이동(집 B 자리 유지)");
        app.handle_list_actions(ListActions { move_group: Some(("집".into(), 0)), ..Default::default() });
        assert_eq!(app.cfg.profiles.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["B", "C", "A"]);
        app.handle_list_actions(ListActions { toggle_group: Some("집".into()), ..Default::default() });
        assert!(app.cfg.collapsed_groups.is_empty());
        app.handle_list_actions(ListActions { toggle_group: Some("집".into()), ..Default::default() });
        assert_eq!(app.cfg.collapsed_groups, ["집"]);
        // 중복 J 상태의 설정 폼을 그려도 패닉이 없어야 한다
        for _ in 0..2 {
            app.draft = Some(Draft::new(app.cfg.profiles[0].clone(), false));
            draw(&ctx, |ui| {
                app.ui_form(ui);
                app.ui_form_buttons(ui);
            });
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn draft_apply_and_cancel() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("nc_ui_test3_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        unsafe {
            std::env::set_var("LOCALAPPDATA", base.join("local"));
            std::env::set_var("NASCONNECT_DATA_DIR", base.join("data"));
        }
        let ctx = egui::Context::default();
        let mut app = App::new(ctx.clone(), Manager::new());
        app.cfg.profiles.clear();

        // 새 프로필: [취소]하면 목록에 추가되지 않는다
        let mut p = Profile::default();
        p.name = "새것".into();
        app.draft = Some(Draft::new(p.clone(), true));
        app.show_settings = true;
        app.discard_draft();
        assert!(app.cfg.profiles.is_empty() && !app.show_settings);

        // 새 프로필: [적용]하면 추가되고 파일에도 저장된다
        app.draft = Some(Draft::new(p, true));
        app.show_settings = true;
        app.apply_draft();
        assert_eq!(app.cfg.profiles.len(), 1);
        assert_eq!(app.cfg.profiles[0].name, "새것");
        assert!(!app.show_settings && app.draft.is_none());
        assert!(config::load().unwrap().profiles.iter().any(|q| q.name == "새것"), "profiles.json 에 저장");

        // 기존 프로필: 고치기만 하면 반영되지 않고, 변경 여부가 감지된다
        let mut d = Draft::new(app.cfg.profiles[0].clone(), false);
        assert!(!d.changed());
        d.p.name = "바꿈".into();
        assert!(d.changed());
        app.draft = Some(d);
        assert_eq!(app.cfg.profiles[0].name, "새것", "적용 전에는 실제 설정이 그대로");
        app.discard_draft();
        assert_eq!(app.cfg.profiles[0].name, "새것");
        assert_eq!(config::load().unwrap().profiles[0].name, "새것");

        // 기존 프로필: [적용]하면 바뀐다(같은 id 로 교체)
        let mut d = Draft::new(app.cfg.profiles[0].clone(), false);
        d.p.name = "바꿈".into();
        app.draft = Some(d);
        app.apply_draft();
        assert_eq!(app.cfg.profiles.len(), 1);
        assert_eq!(config::load().unwrap().profiles[0].name, "바꿈");

        // 비밀번호/키 암호를 입력만 해도 '변경 있음'
        let mut d = Draft::new(app.cfg.profiles[0].clone(), false);
        d.pw = "x".into();
        assert!(d.changed());
        let mut d = Draft::new(app.cfg.profiles[0].clone(), false);
        d.clear_pw = true;
        assert!(d.changed(), "저장된 비밀번호 지우기도 변경");
        let _ = std::fs::remove_dir_all(&base);
    }
}
