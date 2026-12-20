#![windows_subsystem = "windows"]

mod cache;
mod config;
#[cfg(test)]
mod e2e;
mod creds;
mod hostkey;
mod iconart;
mod mount;
mod setup;
mod tray;
mod ui;

use eframe::egui;
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Threading::CreateMutexW;

fn main() -> eframe::Result {
    // 이미 실행 중이면 기존 창을 앞으로 가져오고 종료
    // (NASCONNECT_DATA_DIR 로 데이터 폴더를 따로 지정한 시험용 실행은 별도 인스턴스로 취급)
    let mutex_name: Vec<u16> = {
        let suffix = std::env::var("NASCONNECT_DATA_DIR").map(|d| format!("_{:x}", d.bytes().fold(5381u64, |h, b| h.wrapping_mul(33) ^ b as u64))).unwrap_or_default();
        format!("Local\\NASConnect_SingleInstance{suffix}").encode_utf16().chain(std::iter::once(0)).collect()
    };
    let _guard = unsafe {
        let h = CreateMutexW(None, true, windows::core::PCWSTR(mutex_name.as_ptr()));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            tray::show_main_window();
            return Ok(());
        }
        h
    };

    let start_hidden = std::env::args().any(|a| a == "--tray");
    let mgr = mount::Manager::new();
    mgr.start_monitor();
    tray::spawn(mgr.clone());

    let icon = egui::IconData { rgba: tray::make_icon_rgba(255, 64), width: 64, height: 64 };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(tray::WINDOW_TITLE)
            .with_inner_size([860.0, 620.0])
            .with_min_inner_size([720.0, 480.0])
            .with_icon(icon)
            .with_visible(!start_hidden),
        ..Default::default()
    };
    let m2 = mgr.clone();
    eframe::run_native(
        tray::WINDOW_TITLE,
        options,
        Box::new(move |cc| {
            ui::setup_fonts(&cc.egui_ctx);
            let app = ui::App::new(cc.egui_ctx.clone(), m2);
            app.auto_connect();
            Ok(Box::new(app))
        }),
    )
}
