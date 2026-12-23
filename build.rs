include!("src/iconart.rs");

// BMP(DIB) 항목으로 ICO 를 만든다.
fn make_ico(sizes: &[u32]) -> Vec<u8> {
    let mut entries: Vec<(u32, Vec<u8>)> = vec![];
    for &s in sizes {
        let rgba = render(255, s);
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&(s as i32).to_le_bytes());
        dib.extend_from_slice(&((s * 2) as i32).to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&32u16.to_le_bytes());
        dib.extend_from_slice(&[0u8; 24]);
        for y in (0..s).rev() {
            for x in 0..s {
                let i = ((y * s + x) * 4) as usize;
                dib.extend_from_slice(&[rgba[i + 2], rgba[i + 1], rgba[i], rgba[i + 3]]);
            }
        }
        let row = ((s + 31) / 32 * 4) as usize;
        dib.extend(std::iter::repeat(0u8).take(row * s as usize));
        entries.push((s, dib));
    }
    let mut ico = vec![0, 0, 1, 0];
    ico.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * entries.len() as u32;
    for (s, d) in &entries {
        ico.push(if *s >= 256 { 0 } else { *s as u8 });
        ico.push(if *s >= 256 { 0 } else { *s as u8 });
        ico.extend_from_slice(&[0, 0, 1, 0, 32, 0]);
        ico.extend_from_slice(&(d.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += d.len() as u32;
    }
    for (_, d) in entries {
        ico.extend(d);
    }
    ico
}

fn main() {
    println!("cargo:rerun-if-changed=src/iconart.rs");
    println!("cargo:rerun-if-changed=build.rs");
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let ico_path = out.join("app.ico");
    std::fs::write(&ico_path, make_ico(&[16, 24, 32, 48, 64, 256])).unwrap();
    if std::env::var("CARGO_CFG_TARGET_OS").map(|v| v == "windows").unwrap_or(false) {
        let mut res = winresource::WindowsResource::new();
        res.set_icon(ico_path.to_str().unwrap());
        res.set("ProductName", "NASConnect");
        res.set("CompanyName", "fox");
        res.set("LegalCopyright", "Copyright (c) 2026 fox");
        res.set("FileDescription", "NASConnect - NAS 마운트 도구");
        // 시스템 DPI 인식: 모니터마다 배율이 달라도 경계를 넘을 때 창 크기 재계산이 없게 한다
        res.set_manifest(
            r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true</dpiAware>
    </windowsSettings>
  </application>
</assembly>"#,
        );
        if let Err(e) = res.compile() {
            println!("cargo:warning=아이콘 리소스를 넣지 못했습니다: {e}");
        }
    }
}
