//! 시스템 트레이: 별도 스레드에서 자체 메시지 루프로 동작 (창이 숨겨져 있어도 갱신/반응).
use crate::mount::Manager;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, FindWindowW, IsWindowVisible, MSG, PM_REMOVE, PeekMessageW, SW_HIDE, SW_RESTORE, SW_SHOW,
    SetForegroundWindow, ShowWindow, TranslateMessage,
};
use windows::core::w;

pub static TRAY_OK: AtomicBool = AtomicBool::new(false);
pub const WINDOW_TITLE: &str = "NASConnect";
/// winit 창 클래스. 제목만으로 찾으면 이름이 같은 탐색기 폴더 창이 잡힐 수 있다.
const WINDOW_CLASS: windows::core::PCWSTR = w!("Window Class");

pub fn make_icon_rgba(state: u8, size: u32) -> Vec<u8> {
    crate::iconart::render(state, size)
}

fn icon(state: u8) -> Icon {
    Icon::from_rgba(make_icon_rgba(state, 32), 32, 32).expect("icon")
}

pub fn show_main_window() {
    unsafe {
        if let Ok(h) = FindWindowW(WINDOW_CLASS, w!("NASConnect")) {
            let _ = ShowWindow(h, SW_RESTORE);
            let _ = ShowWindow(h, SW_SHOW);
            let _ = SetForegroundWindow(h);
        }
    }
}

pub fn hide_main_window() {
    unsafe {
        if let Ok(h) = FindWindowW(WINDOW_CLASS, w!("NASConnect")) {
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
    schedule_trim();
}

static TRIM_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 창을 숨긴 뒤 잠시 기다렸다가 작업 집합을 비운다(쓰지 않는 메모리를 Windows 가 회수).
/// 창을 다시 열면 필요한 부분만 되살아난다.
fn schedule_trim() {
    use std::sync::atomic::Ordering;
    if TRIM_PENDING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(3));
        unsafe {
            if let Ok(h) = FindWindowW(WINDOW_CLASS, w!("NASConnect")) {
                if !IsWindowVisible(h).as_bool() {
                    let _ = windows::Win32::System::ProcessStatus::K32EmptyWorkingSet(windows::Win32::System::Threading::GetCurrentProcess());
                }
            }
        }
        TRIM_PENDING.store(false, Ordering::SeqCst);
    });
}

fn toggle_main_window() {
    unsafe {
        if let Ok(h) = FindWindowW(WINDOW_CLASS, w!("NASConnect")) {
            if IsWindowVisible(h).as_bool() {
                let _ = ShowWindow(h, SW_HIDE);
                schedule_trim();
            } else {
                show_main_window();
            }
        }
    }
}

pub fn spawn(mgr: Arc<Manager>) {
    std::thread::spawn(move || {
        // 메인 창은 시스템 DPI 인식(모니터 경계 이동 문제 우회)이지만, 트레이 창과 메뉴는
        // 모니터별(PerMonitorV2) 좌표로 동작해야 메뉴가 클릭한 자리에 뜬다.
        unsafe {
            #[link(name = "user32")]
            unsafe extern "system" {
                fn SetThreadDpiAwarenessContext(ctx: isize) -> isize;
            }
            SetThreadDpiAwarenessContext(-4); // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
        }
        let menu = Menu::new();
        let open = MenuItem::new("창 열기", true, None);
        let quit = MenuItem::new("종료 (모든 연결 해제)", true, None);
        let _ = menu.append_items(&[&open, &PredefinedMenuItem::separator(), &quit]);
        let (open_id, quit_id) = (open.id().clone(), quit.id().clone());
        let tray = match TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip(concat!("NASConnect v", env!("CARGO_PKG_VERSION"), " - 연결 없음"))
            .with_icon(icon(0))
            .build()
        {
            Ok(t) => t,
            Err(e) => {
                mgr.log(format!("트레이 아이콘 생성 실패: {e}"));
                return;
            }
        };
        TRAY_OK.store(true, Ordering::SeqCst);
        let mut last = 255u8;
        let mut quit_at: Option<std::time::Instant> = None;
        loop {
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
                if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                    toggle_main_window();
                }
                if let TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } = ev {
                    show_main_window();
                }
            }
            while let Ok(ev) = MenuEvent::receiver().try_recv() {
                if ev.id == open_id {
                    show_main_window();
                } else if ev.id == quit_id {
                    mgr.log("종료: 모든 연결을 해제합니다.");
                    mgr.begin_quit();
                    quit_at = Some(std::time::Instant::now());
                }
            }
            // 해제(업로드)가 모두 끝나야 종료한다. 바로 끝나지 않으면 창을 열어 진행 상황을 보여 준다.
            if mgr.quit_ready() {
                std::process::exit(0);
            }
            if quit_at.is_some_and(|t| t.elapsed() > Duration::from_secs(2)) {
                quit_at = None;
                if mgr.is_quitting() {
                    show_main_window();
                }
            }
            let st = mgr.overall();
            if st != last {
                last = st;
                let _ = tray.set_icon(Some(icon(st)));
                let tip = match st {
                    1 => concat!("NASConnect v", env!("CARGO_PKG_VERSION"), " - 연결됨"),
                    2 => concat!("NASConnect v", env!("CARGO_PKG_VERSION"), " - 연결 중 / 재시도 중"),
                    3 => concat!("NASConnect v", env!("CARGO_PKG_VERSION"), " - 오류 (창을 열어 확인)"),
                    _ => concat!("NASConnect v", env!("CARGO_PKG_VERSION"), " - 연결 없음"),
                };
                let _ = tray.set_tooltip(Some(tip));
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    });
}
