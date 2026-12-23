//! rclone VFS 캐시 관리: 크기/미업로드 파일 확인과 삭제.
//! 캐시 구조: <cache>/<프로필id>/vfs/... (데이터), vfsMeta/... (메타 JSON, "Dirty": true = NAS 로 아직 안 올라감)
use crate::config;
use std::path::{Path, PathBuf};

#[derive(Clone, Default, Debug, PartialEq)]
pub struct CacheInfo {
    pub bytes: u64,
    /// NAS 로 아직 올라가지 않은 파일 수
    pub dirty: usize,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric())
}

fn root_of(id: &str) -> Option<PathBuf> {
    valid_id(id).then(|| config::cache_dir().join(id))
}

fn dir_size(p: &Path) -> u64 {
    let mut total = 0;
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            match e.metadata() {
                Ok(m) if m.is_dir() => total += dir_size(&e.path()),
                Ok(m) => total += m.len(),
                _ => {}
            }
        }
    }
    total
}

fn count_dirty(p: &Path) -> usize {
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                n += count_dirty(&path);
            } else if let Ok(s) = std::fs::read_to_string(&path) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
                    if v.get("Dirty").and_then(|d| d.as_bool()) == Some(true) {
                        n += 1;
                    }
                }
            }
        }
    }
    n
}

pub fn info_at(root: &Path) -> CacheInfo {
    CacheInfo { bytes: dir_size(root), dirty: count_dirty(&root.join("vfsMeta")) }
}

pub fn info(id: &str) -> CacheInfo {
    root_of(id).map(|r| info_at(&r)).unwrap_or_default()
}

/// 모든 데이터 파일에 메타 정보가 있고 '올라감'으로 표시돼 있을 때만 true. 하나라도 확실하지 않으면 false.
fn all_uploaded(data: &Path, meta: &Path) -> bool {
    let uploaded = |m: &Path| {
        std::fs::read_to_string(m)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| v.get("Dirty").and_then(|d| d.as_bool()))
            == Some(false)
    };
    fn walk(p: &Path, f: &mut dyn FnMut(&Path) -> bool) -> bool {
        match std::fs::read_dir(p) {
            Ok(rd) => rd.into_iter().all(|e| match e {
                Ok(e) => match e.file_type() {
                    Ok(t) if t.is_dir() => walk(&e.path(), f),
                    Ok(_) => f(&e.path()),
                    Err(_) => false,
                },
                Err(_) => false,
            }),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        }
    }
    walk(meta, &mut |m| uploaded(m)) && walk(data, &mut |d| d.strip_prefix(data).is_ok_and(|r| uploaded(&meta.join(r))))
}

/// `current` 가 아닌 예전 캐시 폴더 중 모두 올라간 것만 지운다. 남긴 폴더 수를 돌려준다.
pub fn remove_uploaded_except(id: &str, current: &str) -> usize {
    root_of(id).map(|r| remove_uploaded_except_at(&r, current)).unwrap_or(0)
}

fn remove_uploaded_except_at(root: &Path, current: &str) -> usize {
    let (vfs, vfs_meta) = (root.join("vfs"), root.join("vfsMeta"));
    let mut names = std::collections::BTreeSet::new();
    for d in [&vfs, &vfs_meta] {
        if let Ok(rd) = std::fs::read_dir(d) {
            names.extend(rd.flatten().filter(|e| e.path().is_dir()).map(|e| e.file_name()));
        }
    }
    let mut left = 0;
    for n in names {
        if n.to_str() == Some(current) {
            continue;
        }
        let (d, m) = (vfs.join(&n), vfs_meta.join(&n));
        if all_uploaded(&d, &m) {
            // 데이터를 먼저 지운다: 중간에 멈춰도 메타만 남아 다음에 다시 정리된다
            if !d.exists() || std::fs::remove_dir_all(&d).is_ok() {
                let _ = std::fs::remove_dir_all(&m);
            }
        } else {
            left += 1;
        }
    }
    left
}

pub fn folder(id: &str) -> Option<PathBuf> {
    root_of(id).filter(|p| p.exists())
}

/// 캐시 폴더가 있는 모든 프로필 id (삭제된 프로필의 고아 캐시 포함)
pub fn all_ids() -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(config::cache_dir())
        .map(|rd| rd.flatten().filter(|e| e.path().is_dir()).filter_map(|e| e.file_name().into_string().ok()).filter(|n| valid_id(n)).collect())
        .unwrap_or_default();
    v.sort();
    v
}

/// 캐시와 rclone 로그를 지운다. (연결 중이면 호출하지 말 것)
pub fn clear(id: &str) -> Result<(), String> {
    let Some(root) = root_of(id) else { return Err("잘못된 캐시 이름입니다.".into()) };
    if root.exists() {
        std::fs::remove_dir_all(&root).map_err(|e| format!("캐시 삭제 실패(사용 중인 파일이 있을 수 있습니다): {e}"))?;
    }
    let _ = std::fs::remove_file(config::logs_dir().join(format!("rclone-{id}.log")));
    Ok(())
}

pub fn fmt_size(b: u64) -> String {
    const U: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < 3 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{b} B") } else { format!("{v:.1} {}", U[i]) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_folders_are_removed_only_when_everything_is_uploaded() {
        let base = std::env::temp_dir().join(format!("nc_cache_old_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let put = |folder: &str, meta: Option<&str>| {
            let (d, m) = (base.join("vfs").join(folder).join("sub"), base.join("vfsMeta").join(folder).join("sub"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::create_dir_all(&m).unwrap();
            std::fs::write(d.join("a.bin"), b"data").unwrap();
            if let Some(s) = meta {
                std::fs::write(m.join("a.bin"), s).unwrap();
            }
        };
        put("NC{now}", Some(r#"{"Dirty": false}"#));
        put("NC{clean}", Some(r#"{"Dirty": false}"#));
        put("NC{dirty}", Some(r#"{"Dirty": true}"#));
        put("NC{broken}", Some("{"));
        put("NC{nometa}", None);
        assert_eq!(remove_uploaded_except_at(&base, "NC{now}"), 3);
        let left = |n: &str| base.join("vfs").join(n).join("sub/a.bin").exists();
        assert!(left("NC{now}") && left("NC{dirty}") && left("NC{broken}") && left("NC{nometa}"));
        assert!(!base.join("vfs/NC{clean}").exists() && !base.join("vfsMeta/NC{clean}").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn detects_dirty_meta_and_sizes_and_clears() {
        let base = std::env::temp_dir().join(format!("nc_cache_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let meta = base.join("vfsMeta/NC/sub");
        let data = base.join("vfs/NC/sub");
        std::fs::create_dir_all(&meta).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        // rclone 은 탭 들여쓰기 JSON 으로 저장한다
        std::fs::write(meta.join("a.bin"), "{\n\t\"ModTime\": \"2026-01-01T00:00:00Z\",\n\t\"Size\": 5,\n\t\"Dirty\": true\n}\n").unwrap();
        std::fs::write(meta.join("b.bin"), "{\n\t\"Size\": 5,\n\t\"Dirty\": false\n}\n").unwrap();
        std::fs::write(data.join("a.bin"), b"12345").unwrap();
        let i = info_at(&base);
        assert_eq!(i.dirty, 1);
        assert!(i.bytes >= 5);
        assert_eq!(fmt_size(1536), "1.5 KB");
        assert!(clear("../x").is_err());
        let _ = std::fs::remove_dir_all(&base);
    }
}
