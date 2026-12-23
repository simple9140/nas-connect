//! Windows 자격 증명 관리자(Credential Manager) 저장소. 비밀번호는 JSON/로그에 남기지 않는다.
use keyring::Entry;

const SERVICE: &str = "NASConnect";

fn entry(key: &str) -> Option<Entry> {
    Entry::new(SERVICE, key).ok()
}

pub fn pw_key(profile_id: &str) -> String {
    format!("{profile_id}:password")
}
pub fn keypass_key(profile_id: &str) -> String {
    format!("{profile_id}:keypass")
}

/// rclone 형식으로 바꿔 둔 값의 이름 (비밀번호가 같으면 같은 값을 다시 쓰기 위한 보관용)
pub fn obscured_key(key: &str) -> String {
    format!("{key}:rclone")
}

pub fn set(key: &str, secret: &str) -> Result<(), String> {
    entry(key)
        .ok_or("자격 증명 저장소를 열 수 없습니다")?
        .set_password(secret)
        .map_err(|e| format!("자격 증명 저장 실패: {e}"))
}

pub fn get(key: &str) -> Option<String> {
    entry(key)?.get_password().ok()
}

pub fn exists(key: &str) -> bool {
    get(key).is_some()
}

pub fn delete(key: &str) {
    for k in [key.to_string(), obscured_key(key)] {
        if let Some(e) = entry(&k) {
            let _ = e.delete_credential();
        }
    }
}
