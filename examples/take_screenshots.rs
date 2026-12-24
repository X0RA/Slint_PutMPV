slint::slint! {
    import { MainPreview } from "../ui/previews/main-preview.slint";
    export component Preview inherits MainPreview {
        in-out property <int> active_view <=> root.view;
    }
}

fn save_png(path: &str, width: u32, height: u32, rgba: &[u8]) {
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                if (crc & 1) != 0 {
                    crc = (crc >> 1) ^ 0xEDB8_8320;
                } else {
                    crc >>= 1;
                }
            }
        }
        !crc
    }

    fn write_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc_input = Vec::with_capacity(4 + data.len());
        crc_input.extend_from_slice(kind);
        crc_input.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
    }

    let mut png = Vec::new();
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // RGBA
    ihdr.push(0); // compression
    ihdr.push(0); // filter
    ihdr.push(0); // interlace
    write_chunk(&mut png, b"IHDR", &ihdr);

    let mut raw = Vec::with_capacity((height as usize) * (1 + (width as usize) * 4));
    for y in 0..height as usize {
        raw.push(0); // filter type None
        let start = y * (width as usize) * 4;
        raw.extend_from_slice(&rgba[start..start + (width as usize) * 4]);
    }
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(&raw).unwrap();
    let compressed = encoder.finish().unwrap();
    write_chunk(&mut png, b"IDAT", &compressed);
    write_chunk(&mut png, b"IEND", &[]);

    std::fs::write(path, png).unwrap();
}

fn main() -> Result<(), slint::PlatformError> {
    use slint::ComponentHandle;
    use std::cell::Cell;
    use std::rc::Rc;

    let out_dir = std::env::var("SCREENSHOT_DIR").unwrap_or_else(|_| ".".to_string());
    let _ = std::fs::create_dir_all(&out_dir);

    let ui = Preview::new()?;
    let views: Vec<(i32, &str)> = vec![
        (4, "01_media.png"),
        (3, "02_files.png"),
        (5, "03_transfers.png"),
        (9, "04_discover.png"),
        (6, "05_settings.png"),
    ];

    let step = Rc::new(Cell::new(0usize));
    let ui_weak = ui.as_weak();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(500),
        move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let idx = step.get();
            if idx == 0 {
                // First tick: view 4 is already set, wait one tick for initial render
                step.set(1);
                return;
            }
            let capture_idx = idx - 1;
            if capture_idx < views.len() {
                let (_, filename) = views[capture_idx];
                match ui.window().take_snapshot() {
                    Ok(buf) => {
                        let path = format!("{}/{}", out_dir, filename);
                        save_png(&path, buf.width(), buf.height(), buf.as_bytes());
                        println!("Saved {}", path);
                    }
                    Err(e) => {
                        eprintln!("Snapshot failed for {}: {:?}", filename, e);
                    }
                }
            }
            let next_idx = capture_idx + 1;
            if next_idx < views.len() {
                ui.set_active_view(views[next_idx].0);
                step.set(idx + 1);
            } else {
                let _ = slint::quit_event_loop();
            }
        },
    );

    ui.run()
}
