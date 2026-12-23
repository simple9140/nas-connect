//! 준비 상태 확인과 설치 도우미 (rclone / WinFsp). 사용자가 버튼을 누를 때만 내려받는다.
use crate::config;
use crate::mount::rclone_exe;
use sha2::{Digest, Sha256};
use std::io::{Cursor, Read};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use windows::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const UA: &str = "NASConnect";

/// Windows 기본 프로그램은 전체 경로로 실행한다. 이름만 쓰면 exe와 같은 폴더의 가짜 파일이 실행될 수 있다.
fn windows_dir() -> PathBuf {
    let mut buf = [0u16; 260];
    let n = unsafe { GetSystemWindowsDirectoryW(Some(&mut buf)) } as usize;
    if n == 0 || n > buf.len() { PathBuf::from(r"C:\Windows") } else { PathBuf::from(String::from_utf16_lossy(&buf[..n])) }
}
fn powershell_exe() -> PathBuf {
    windows_dir().join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
}
fn msiexec_exe() -> PathBuf {
    windows_dir().join(r"System32\msiexec.exe")
}
/// Windows 선택적 기능(OpenSSH 클라이언트). 설치돼 있지 않으면 없는 파일일 수 있다.
pub fn keyscan_exe() -> PathBuf {
    windows_dir().join(r"System32\OpenSSH\ssh-keyscan.exe")
}
pub fn explorer_exe() -> PathBuf {
    windows_dir().join("explorer.exe")
}

pub fn winfsp_installed() -> bool {
    ["ProgramFiles(x86)", "ProgramFiles"].iter().any(|k| {
        std::env::var_os(k)
            .map(|p| PathBuf::from(p).join(r"WinFsp\bin\winfsp-x64.dll").exists())
            .unwrap_or(false)
    })
}

pub fn rclone_installed() -> bool {
    rclone_exe().exists()
}

/// 설치된 rclone 버전 (예: "v1.70.0")
pub fn rclone_version() -> Option<String> {
    let out = Command::new(rclone_exe()).arg("version").creation_flags(CREATE_NO_WINDOW).output().ok()?;
    String::from_utf8_lossy(&out.stdout).lines().next().map(|l| l.trim().trim_start_matches("rclone ").to_string())
}

fn http_get(url: &str, limit: u64) -> Result<Vec<u8>, String> {
    let mut resp = ureq::get(url)
        .header("User-Agent", UA)
        .call()
        .map_err(|e| format!("다운로드 실패({url}): {e}"))?;
    resp.body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(|e| format!("다운로드 중 오류: {e}"))
}

pub fn latest_rclone_version() -> Result<String, String> {
    let t = String::from_utf8_lossy(&http_get("https://downloads.rclone.org/version.txt", 4096)?).to_string();
    t.split_whitespace()
        .find(|w| w.starts_with('v'))
        .map(|s| s.to_string())
        .ok_or_else(|| "rclone 최신 버전을 확인하지 못했습니다.".to_string())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// 공식 사이트에서 rclone 을 내려받아 SHA256 으로 검증한 뒤 tools\rclone.exe 로 설치
pub fn install_rclone(progress: &dyn Fn(&str)) -> Result<String, String> {
    progress("rclone 최신 버전 확인 중...");
    let ver = latest_rclone_version()?;
    let arch = if cfg!(target_arch = "aarch64") { "windows-arm64" } else { "windows-amd64" };
    let file = format!("rclone-{ver}-{arch}.zip");
    let base = format!("https://downloads.rclone.org/{ver}");
    progress(&format!("rclone {ver} 내려받는 중... (약 25MB)"));
    let zip_bytes = http_get(&format!("{base}/{file}"), 200 * 1024 * 1024)?;
    progress("체크섬 검증 중...");
    let sums = String::from_utf8_lossy(&http_get(&format!("{base}/SHA256SUMS"), 1024 * 1024)?).to_string();
    let expected = sums
        .lines()
        .find(|l| l.trim_end().ends_with(&file))
        .and_then(|l| l.split_whitespace().next())
        .ok_or("공식 체크섬 목록에서 해당 파일을 찾지 못했습니다.")?
        .to_lowercase();
    let actual = hex(&Sha256::digest(&zip_bytes));
    if expected != actual {
        return Err("내려받은 파일의 체크섬이 공식 값과 달라 설치를 중단했습니다.".into());
    }
    extract_rclone(&zip_bytes)?;
    Ok(format!("rclone {ver} 설치 완료"))
}

fn extract_rclone(zip_bytes: &[u8]) -> Result<(), String> {
    let mut ar = zip::ZipArchive::new(Cursor::new(zip_bytes)).map_err(|e| format!("zip 열기 실패: {e}"))?;
    for i in 0..ar.len() {
        let mut f = ar.by_index(i).map_err(|e| e.to_string())?;
        let Ok(name) = f.name().map(|n| n.to_string()) else { continue };
        if name.ends_with("/rclone.exe") || name == "rclone.exe" {
            let mut buf = Vec::new();
            f.read_to_end(&mut buf).map_err(|e| e.to_string())?;
            let dest = rclone_exe();
            let tmp = dest.with_extension("exe.new");
            std::fs::write(&tmp, &buf).map_err(|e| format!("파일 쓰기 실패: {e}"))?;
            std::fs::rename(&tmp, &dest).map_err(|e| format!("rclone.exe 교체 실패(사용 중이면 연결을 먼저 해제해 주세요): {e}"))?;
            return Ok(());
        }
    }
    Err("zip 안에서 rclone.exe 를 찾지 못했습니다.".into())
}

/// WinFsp 공식 배포(.msi)를 내려받아 서명을 확인하고 설치 프로그램을 실행
pub fn install_winfsp(progress: &dyn Fn(&str)) -> Result<String, String> {
    progress("WinFsp 최신 버전 확인 중...");
    let api = http_get("https://api.github.com/repos/winfsp/winfsp/releases/latest", 4 * 1024 * 1024)?;
    let v: serde_json::Value = serde_json::from_slice(&api).map_err(|e| e.to_string())?;
    let asset = v["assets"]
        .as_array()
        .and_then(|a| a.iter().find(|x| x["name"].as_str().map(|n| n.ends_with(".msi")).unwrap_or(false)))
        .ok_or("WinFsp 설치 파일(.msi)을 찾지 못했습니다.")?;
    let name = asset["name"].as_str().unwrap_or("winfsp.msi").to_string();
    let url = asset["browser_download_url"].as_str().ok_or("다운로드 주소가 없습니다.")?.to_string();
    if !url.starts_with("https://github.com/winfsp/winfsp/") {
        return Err("예상하지 못한 다운로드 주소라 중단했습니다.".into());
    }
    progress(&format!("{name} 내려받는 중..."));
    let bytes = http_get(&url, 100 * 1024 * 1024)?;
    let dir = std::env::temp_dir().join(format!("NASConnect-{}", config::new_id()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(&name);
    std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;
    run_msi(&path, progress)
}

fn verify_signature(path: &Path) -> Result<String, String> {
    let script = "$s = Get-AuthenticodeSignature -LiteralPath $env:NC_FILE; \"$($s.Status)|$($s.SignerCertificate.Subject)\"";
    let out = Command::new(powershell_exe())
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("NC_FILE", path)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("서명 확인 실패: {e}"))?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.starts_with("Valid|") { Ok(s) } else { Err(format!("설치 파일의 디지털 서명이 유효하지 않아 중단했습니다. ({s})")) }
}

fn run_msi(path: &Path, progress: &dyn Fn(&str)) -> Result<String, String> {
    progress("설치 파일 서명 확인 중...");
    let sig = verify_signature(path)?;
    // 서명이 유효해도 다른 회사의 설치 파일이면 실행하지 않는다
    if !sig.contains("Navimatics") {
        return Err(format!("WinFsp 제작사(Navimatics)의 설치 파일이 아니어서 중단했습니다. ({sig})"));
    }
    progress(&format!("WinFsp 설치 창이 열립니다. 관리자 권한 확인에서 '예'를 눌러 주세요. ({})", sig.replace("Valid|", "서명: ")));
    let st = Command::new(msiexec_exe())
        .arg("/i")
        .arg(path)
        .status()
        .map_err(|e| format!("설치 프로그램 실행 실패: {e}"))?;
    // 1641/3010: 설치는 끝났고 다시 시작이 필요함
    if matches!(st.code(), Some(1641 | 3010)) {
        return Ok("WinFsp 설치 완료 - Windows를 다시 시작한 뒤 사용해 주세요.".into());
    }
    if !st.success() {
        return Err("WinFsp 설치가 완료되지 않았습니다(취소되었거나 실패).".into());
    }
    if winfsp_installed() { Ok("WinFsp 설치 완료".into()) } else { Err("설치는 끝났지만 WinFsp 를 찾지 못했습니다. 다시 확인해 주세요.".into()) }
}

/// 인터넷이 막힌 PC용: 직접 고른 rclone.exe / rclone zip / WinFsp msi 로 설치
pub fn install_from_file(path: &Path, progress: &dyn Fn(&str)) -> Result<String, String> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    match ext.as_str() {
        "msi" => run_msi(path, progress),
        "zip" => {
            let b = std::fs::read(path).map_err(|e| e.to_string())?;
            extract_rclone(&b)?;
            Ok("rclone 설치 완료".into())
        }
        "exe" => {
            if path.file_name().and_then(|n| n.to_str()).map(|n| n.eq_ignore_ascii_case("rclone.exe")).unwrap_or(false) {
                std::fs::copy(path, rclone_exe()).map_err(|e| format!("복사 실패: {e}"))?;
                Ok("rclone 설치 완료".into())
            } else {
                Err("rclone.exe, rclone zip, 또는 WinFsp .msi 파일을 선택해 주세요.".into())
            }
        }
        _ => Err("rclone.exe, rclone zip, 또는 WinFsp .msi 파일을 선택해 주세요.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_programs_use_full_path() {
        for p in [powershell_exe(), msiexec_exe(), explorer_exe()] {
            assert!(p.is_absolute() && p.is_file(), "{}", p.display());
        }
    }
}
