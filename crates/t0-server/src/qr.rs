use anyhow::{Context, Result};
use qrcode::{Color, QrCode};
use std::net::{IpAddr, SocketAddr};

/// Formats the mobile PWA pairing URL with one-time `?token=` query parameter.
pub fn pairing_url(addr: SocketAddr, token: &str) -> String {
    match addr.ip() {
        IpAddr::V4(v4) => format!("http://{v4}:{}/?token={token}", addr.port()),
        IpAddr::V6(v6) => format!("http://[{v6}]:{}/?token={token}", addr.port()),
    }
}

/// Renders a crisp Unicode half-block QR code (`▀`, `▄`, `█`, ` `) with a 2-module
/// quiet zone suitable for terminal display (`t0 pair`).
pub fn render_pairing_qr(url: &str) -> Result<String> {
    let code = QrCode::new(url.as_bytes()).context("encoding pairing URL into QR code")?;
    let width = code.width();
    let colors = code.to_colors();
    let quiet: isize = 2;
    let total = width as isize + quiet * 2;

    let is_dark = |x: isize, y: isize| -> bool {
        let mx = x - quiet;
        let my = y - quiet;
        if mx < 0 || my < 0 || mx >= width as isize || my >= width as isize {
            false
        } else {
            colors[(my as usize) * width + (mx as usize)] == Color::Dark
        }
    };

    // Invert dark/light for dark terminals (white modules = bright cells) so phone cameras
    // scan cleanly on matte graphite `#0c0c0e` terminal backgrounds:
    // quiet zone + light modules are solid bright (`█`), dark QR modules are empty (` `).
    let mut out = String::new();
    let mut y = 0;
    while y < total {
        for x in 0..total {
            let top_light = !is_dark(x, y);
            let bottom_light = if y + 1 < total {
                !is_dark(x, y + 1)
            } else {
                true
            };
            let ch = match (top_light, bottom_light) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            };
            out.push(ch);
        }
        out.push('\n');
        y += 2;
    }

    Ok(out)
}
