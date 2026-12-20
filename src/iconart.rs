// NASConnect 아이콘 그리기 (서버 베이 디자인). 앱과 build.rs 가 함께 쓴다 (의존성 없음).
// state: 0 회색, 1 초록, 2 노랑, 3 빨강, 그 외(255) = 상태 점 없음

#[allow(dead_code)]
pub fn render(state: u8, size: u32) -> Vec<u8> {
    const SS: u32 = 4;
    let n = size as usize;
    let mut out = vec![0u8; n * n * 4];
    for y in 0..size {
        for x in 0..size {
            let mut acc = [0f32; 4]; // premultiplied
            for sy in 0..SS {
                for sx in 0..SS {
                    let u = (x * SS + sx) as f32 + 0.5;
                    let v = (y * SS + sy) as f32 + 0.5;
                    let d = (size * SS) as f32;
                    let c = sample(u / d, v / d, state, size);
                    for i in 0..4 {
                        acc[i] += c[i];
                    }
                }
            }
            let k = (SS * SS) as f32;
            let a = acc[3] / k;
            let i = ((y * size + x) * 4) as usize;
            if a > 0.0 {
                for c in 0..3 {
                    out[i + c] = ((acc[c] / k / a) * 255.0).round().clamp(0.0, 255.0) as u8;
                }
            }
            out[i + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

fn inside_rrect(u: f32, v: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> bool {
    if u < x0 || u > x1 || v < y0 || v > y1 {
        return false;
    }
    let dx = (x0 + r - u).max(u - (x1 - r)).max(0.0);
    let dy = (y0 + r - v).max(v - (y1 - r)).max(0.0);
    dx * dx + dy * dy <= r * r
}

fn over(dst: &mut [f32; 4], rgb: [f32; 3], alpha: f32) {
    let k = 1.0 - alpha;
    for i in 0..3 {
        dst[i] = rgb[i] * alpha + dst[i] * k;
    }
    dst[3] = alpha + dst[3] * k;
}

fn sample(u: f32, v: f32, state: u8, size: u32) -> [f32; 4] {
    let c = |r: u8, g: u8, b: u8| [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0];
    let blue = c(31, 111, 235);
    let white = [1.0, 1.0, 1.0];
    let mut px = [0f32; 4];
    if !inside_rrect(u, v, 0.03, 0.03, 0.97, 0.97, 0.22) {
        return px;
    }
    over(&mut px, blue, 1.0);
    // 서버 베이 두 칸
    if inside_rrect(u, v, 0.17, 0.20, 0.83, 0.47, 0.06) {
        over(&mut px, white, 1.0);
    }
    if inside_rrect(u, v, 0.17, 0.53, 0.83, 0.80, 0.06) {
        over(&mut px, white, 0.88);
    }
    // LED 와 슬롯 줄무늬(작은 크기에서는 생략)
    if size >= 20 {
        for cy in [0.335f32, 0.665] {
            if (u - 0.28).powi(2) + (v - cy).powi(2) <= 0.035f32.powi(2) {
                over(&mut px, blue, 1.0);
            }
        }
    }
    if size >= 32 {
        for cy in [0.335f32, 0.665] {
            if inside_rrect(u, v, 0.42, cy - 0.025, 0.72, cy + 0.025, 0.025) {
                over(&mut px, blue, 0.35);
            }
        }
    }
    // 상태 점 (흰 테두리 포함)
    if state <= 3 {
        let col = match state {
            1 => c(46, 160, 67),
            2 => c(230, 170, 20),
            3 => c(210, 50, 50),
            _ => c(130, 135, 145),
        };
        let (cx, cy, r) = (0.74f32, 0.74f32, 0.20f32);
        let d2 = (u - cx).powi(2) + (v - cy).powi(2);
        if d2 <= (r + 0.055).powi(2) {
            over(&mut px, white, 1.0);
        }
        if d2 <= r * r {
            over(&mut px, col, 1.0);
        }
    }
    px
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore]
    fn dump_preview() {
        // 상태별 128px 와 16/32px 를 가로로 이어 붙인 BMP (눈으로 확인용)
        let dir = std::env::var("ICON_PREVIEW_DIR").unwrap();
        let sizes = [(0u8, 128u32), (1, 128), (2, 128), (3, 128), (255, 128), (1, 32), (1, 16)];
        let w: u32 = sizes.iter().map(|(_, s)| s + 8).sum();
        let h = 128u32;
        let mut canvas = vec![255u8; (w * h * 4) as usize]; // 흰 배경
        let mut x0 = 0;
        for (st, s) in sizes {
            let img = super::render(st, s);
            for y in 0..s {
                for x in 0..s {
                    let i = ((y * s + x) * 4) as usize;
                    let a = img[i + 3] as f32 / 255.0;
                    let j = (((y + (h - s) / 2) * w + x0 + x) * 4) as usize;
                    for c in 0..3 {
                        canvas[j + c] = (img[i + c] as f32 * a + 255.0 * (1.0 - a)) as u8;
                    }
                }
            }
            x0 += s + 8;
        }
        let mut bmp = vec![b'B', b'M'];
        let data = (w * h * 4) as u32;
        bmp.extend_from_slice(&(54 + data).to_le_bytes());
        bmp.extend_from_slice(&[0, 0, 0, 0]);
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&(w as i32).to_le_bytes());
        bmp.extend_from_slice(&(-(h as i32)).to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&32u16.to_le_bytes());
        bmp.extend_from_slice(&[0u8; 24]);
        for p in canvas.chunks(4) {
            bmp.extend_from_slice(&[p[2], p[1], p[0], 255]);
        }
        std::fs::write(format!("{dir}/icons.bmp"), bmp).unwrap();
    }
}
