// PinPicture (Rust port) — pin any picture to the desktop: topmost,
// click-through, transparent, animated. One process per pinned picture.
//
// Original Delphi/FireMonkey program: https://github.com/vhanla/PinPicture
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use eframe::egui::{self, Align2, Color32, Pos2, Rect, Sense, TextureOptions, Vec2};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, TrayIcon, TrayIconAttributes, TrayIconEvent};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_NAME: &str = "PinPicture";

// Segoe MDL2 Assets glyphs (same code points the Delphi version used)
const G_BARFLIP: char = '\u{E90B}'; // switch drag bar top/bottom
const G_INFO: char = '\u{E946}'; // about
const G_OPEN: char = '\u{E8E5}'; // open picture(s)
const G_SETTINGS: char = '\u{E9E9}'; // rotation/settings panel
const G_CLICK: char = '\u{E8B0}'; // click-through
const G_PIN_ON: char = '\u{E840}'; // topmost on
const G_PIN_OFF: char = '\u{E77A}'; // topmost off
const G_CLOSE: char = '\u{E711}'; // close

const PERSPECTIVE: f32 = 900.0;
const BAR_H: f32 = 38.0;

/// Window-level flags shared between the UI thread and the tray polling thread.
#[derive(Clone, Copy)]
struct Flags {
    hidden: bool,
    topmost: bool,
    click_through: bool,
}

// ---- portable state: per-picture geometry saved in PinPicture.cfg next to the exe ----
#[derive(Clone, Copy)]
struct SavedGeom {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    topmost: bool,
    click: bool,
    lock: bool,
}

fn cfg_path() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    Some(dir.join("PinPicture.cfg"))
}

fn read_cfg_lines() -> Vec<String> {
    cfg_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| {
            t.lines()
                .filter(|l| !l.trim().is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// `last=<path>` — most recent pin; a bare launch (auto-start) reopens it.
fn cfg_last() -> Option<String> {
    for l in read_cfg_lines() {
        if let Some(rest) = l.strip_prefix("last=") {
            if !rest.is_empty() && std::path::Path::new(rest).exists() {
                return Some(rest.to_owned());
            }
        }
    }
    None
}

/// `geom=<path>|x|y|w|h|top`
fn cfg_geom(key: &str) -> Option<SavedGeom> {
    let pre = format!("geom={}|", key);
    for l in read_cfg_lines() {
        if let Some(rest) = l.strip_prefix(&pre) {
            let mut it = rest.split('|');
            let g = SavedGeom {
                x: it.next()?.parse().ok()?,
                y: it.next()?.parse().ok()?,
                w: it.next()?.parse().ok()?,
                h: it.next()?.parse().ok()?,
                topmost: it.next().map(|v| v != "0").unwrap_or(true),
                click: it.next().map(|v| v != "0").unwrap_or(false),
                lock: it.next().map(|v| v != "0").unwrap_or(false),
            };
            return Some(g);
        }
    }
    None
}

fn cfg_write(key: &str, g: SavedGeom, as_last: bool) {
    let Some(path) = cfg_path() else { return };
    let pre = format!("geom={}|", key);
    let row = format!(
        "geom={}|{:.1}|{:.1}|{:.1}|{:.1}|{}|{}|{}",
        key,
        g.x,
        g.y,
        g.w,
        g.h,
        if g.topmost { '1' } else { '0' },
        if g.click { '1' } else { '0' },
        if g.lock { '1' } else { '0' }
    );
    let mut lines: Vec<String> = Vec::new();
    let mut replaced = false;
    for l in read_cfg_lines() {
        if l.starts_with(&pre) {
            lines.push(row.clone());
            replaced = true;
        } else if as_last && l.starts_with("last=") {
            lines.push(format!("last={}", key));
        } else {
            lines.push(l);
        }
    }
    if !replaced {
        lines.push(row);
    }
    if as_last && !lines.iter().any(|l| l.starts_with("last=")) {
        lines.push(format!("last={}", key));
    }
    let _ = std::fs::write(path, lines.join("\n") + "\n");
}

/// Drop the remembered selection ("Remove image"): an auto-start launch at
/// the next logon then has nothing to pin and quietly exits. Geometry and
/// strokes of the un-pinned picture stay in the cfg for its next appearance.
fn cfg_clear_last() {
    let Some(path) = cfg_path() else { return };
    let lines: Vec<String> = read_cfg_lines()
        .into_iter()
        .filter(|l| !l.starts_with("last="))
        .collect();
    let _ = std::fs::write(path, lines.join("\n") + "\n");
}

struct FrameImg {
    img: egui::ColorImage,
    dur: Duration,
}

struct PinImage {
    frames: Vec<FrameImg>,
    cur: usize,
    next_at: f64,
    tex: egui::TextureHandle,
    size_px: Vec2,
}

/// One annotation stroke; points are normalized (0..1) to the picture rect.
#[derive(Clone)]
struct StrokeRec {
    tool: u8, // 1 = pen, 2 = highlighter
    width: f32,
    color: Color32,
    pts: Vec<(f32, f32)>,
}

/// highlighter ink is translucent by design so text shows through
const HL_ALPHA: u8 = 110;

fn default_tool_color(tool: u8) -> Color32 {
    if tool == 2 {
        Color32::from_rgb(255, 235, 59) // classic highlighter yellow
    } else {
        Color32::from_rgb(20, 20, 20)
    }
}

/// strokes file colors are plain 6-digit RRGGBB hex (highlighter alpha is
/// applied per tool at ink time). Color32 stores PREMULTIPLIED sRGBA, so the
/// unmultiplied form is the one that round-trips — to_array() would save the
/// alpha-baked color and darken the highlight on every reload.
fn color_hex(c: Color32) -> String {
    let a = c.to_srgba_unmultiplied();
    format!("{:02X}{:02X}{:02X}", a[0], a[1], a[2])
}

fn parse_hex_color(s: &str) -> Option<Color32> {
    if s.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&s[0..2], 16).ok()?;
    let g = u8::from_str_radix(&s[2..4], 16).ok()?;
    let b = u8::from_str_radix(&s[4..6], 16).ok()?;
    Some(Color32::from_rgb(r, g, b))
}

/// Strokes live in anno_<fnv1a64(path)>.strokes next to the exe. The picture
/// file on disk is never modified.
fn anno_path(key: &str) -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    Some(dir.join(format!("anno_{:016x}.strokes", h)))
}

fn load_strokes(key: &str) -> Vec<StrokeRec> {
    let Some(p) = anno_path(key) else { return Vec::new() };
    let Ok(text) = std::fs::read_to_string(p) else { return Vec::new() };
    let mut out = Vec::new();
    for line in text.lines() {
        let mut it = line.split('|');
        let (Some(t), Some(w), Some(f3)) = (it.next(), it.next(), it.next()) else { continue };
        let tool = match t {
            "P" => 1u8,
            "H" => 2u8,
            _ => continue,
        };
        let Ok(width) = w.parse::<f32>() else { continue };
        // pre-color files put the points in field 3; current files put RRGGBB there
        let (pts, color) = if f3.contains(',') {
            (f3, None)
        } else {
            match it.next() {
                Some(p) => (p, parse_hex_color(f3)),
                None => continue,
            }
        };
        let mut v = Vec::new();
        for pair in pts.split(' ') {
            let mut xy = pair.split(',');
            if let (Some(x), Some(y)) = (
                xy.next().and_then(|t| t.parse().ok()),
                xy.next().and_then(|t| t.parse().ok()),
            ) {
                v.push((x, y));
            }
        }
        if v.len() >= 2 {
            let mut color = color.unwrap_or_else(|| default_tool_color(tool));
            if tool == 2 {
                // the strokes file stores plain RGB; the highlighter's
                // see-through alpha is a property of the tool, re-apply it
                let a = color.to_array();
                color = Color32::from_rgba_unmultiplied(a[0], a[1], a[2], HL_ALPHA);
            }
            out.push(StrokeRec { tool, width, color, pts: v });
        }
    }
    out
}

fn save_strokes(key: &str, strokes: &[StrokeRec]) {
    let Some(path) = anno_path(key) else { return };
    let mut text = String::from("# PinPicture annotations - points are 0..1 of the picture rect\n");
    for st in strokes {
        text.push_str(if st.tool == 2 { "H|" } else { "P|" });
        text.push_str(&format!("{:.1}|{}|", st.width, color_hex(st.color)));
        let pts: Vec<String> = st.pts.iter().map(|(x, y)| format!("{:.5},{:.5}", x, y)).collect();
        text.push_str(&pts.join(" "));
        text.push('\n');
    }
    let _ = std::fs::write(path, text);
}

/// simple global option line in PinPicture.cfg (e.g. "pen=2.5")
fn cfg_get_line(tag: &str) -> Option<String> {
    let pre = format!("{}=", tag);
    for l in read_cfg_lines() {
        if let Some(rest) = l.strip_prefix(&pre) {
            return Some(rest.to_owned());
        }
    }
    None
}

fn cfg_set_line(tag: &str, val: &str) {
    let Some(path) = cfg_path() else { return };
    let pre = format!("{}=", tag);
    let line = format!("{}={}", tag, val);
    let mut lines = read_cfg_lines();
    let mut done = false;
    for l in lines.iter_mut() {
        if l.starts_with(&pre) {
            *l = line.clone();
            done = true;
        }
    }
    if !done {
        lines.push(line);
    }
    let _ = std::fs::write(path, lines.join("\n") + "\n");
}

impl PinImage {
    fn current_dur(&self) -> Duration {
        self.frames[self.cur].dur
    }
}

/// Some Windows GL drivers cap textures at ~2048px — downscale bigger
/// pictures at load so they don't upload-fail into a blank (black/white) window
/// (egui adds a 2px atlas border, so we stay a bit below the cap).
const MAX_TEX: u32 = 1900;

fn fit_rgba(img: image::RgbaImage) -> image::RgbaImage {
    let (w, h) = (img.width(), img.height());
    if w.max(h) <= MAX_TEX {
        return img;
    }
    let s = MAX_TEX as f64 / w.max(h) as f64;
    let nw = ((w as f64 * s).round() as u32).max(1);
    let nh = ((h as f64 * s).round() as u32).max(1);
    image::imageops::resize(&img, nw, nh, image::imageops::FilterType::Triangle)
}

fn color_image(img: &image::RgbaImage) -> egui::ColorImage {
    egui::ColorImage::from_rgba_unmultiplied(
        [img.width() as usize, img.height() as usize],
        img.as_raw(),
    )
}

fn load_pin_image(ctx: &egui::Context, path: &Path) -> Option<PinImage> {
    let bytes = std::fs::read(path).ok()?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let frames: Vec<FrameImg> = if ext == "gif" {
        use image::AnimationDecoder;
        let dec = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(&bytes)).ok()?;
        dec.into_frames()
            .collect_frames()
            .ok()?
            .into_iter()
            .map(|f| {
                let dur: Duration = f.delay().into();
                let img = fit_rgba(f.into_buffer());
                FrameImg { img: color_image(&img), dur }
            })
            .collect()
    } else {
        let img = image::ImageReader::new(std::io::Cursor::new(&bytes))
            .with_guessed_format()
            .ok()?
            .decode()
            .ok()?
            .to_rgba8();
        let img = fit_rgba(img);
        vec![FrameImg { img: color_image(&img), dur: Duration::MAX }]
    };
    if frames.is_empty() {
        return None;
    }
    let sz = frames[0].img.size;
    let size_px = Vec2::new(sz[0] as f32, sz[1] as f32);
    let tex = ctx.load_texture("pin", frames[0].img.clone(), TextureOptions::LINEAR);
    Some(PinImage { frames, cur: 0, next_at: 0.0, tex, size_px })
}

fn tray_icon_from_ico() -> Option<Icon> {
    let img = image::ImageReader::new(std::io::Cursor::new(
        include_bytes!("../assets/ico_white.ico").to_vec(),
    ))
    .with_guessed_format()
    .ok()?
    .decode()
    .ok()?
    .to_rgba8();
    let side = img.width().min(img.height());
    if side < 8 {
        return None;
    }
    Icon::from_rgba(img.to_vec(), img.width(), img.height()).ok()
}

fn autostart_get() -> bool {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    match hkcu.open_subkey(RUN_KEY) {
        Ok(k) => matches!(k.get_value::<String, _>(RUN_NAME), Ok(ref v) if !v.is_empty()),
        Err(_) => false,
    }
}

fn autostart_set(enable: bool) -> Result<(), String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if enable {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let (k, _) = hkcu.create_subkey(RUN_KEY).map_err(|e| e.to_string())?;
        k.set_value(RUN_NAME, &format!("\"{}\" --startup", exe.display())).map_err(|e| e.to_string())
    } else {
        if let Ok(k) = hkcu.open_subkey(RUN_KEY) {
            let _ = k.delete_value(RUN_NAME);
        }
        Ok(())
    }
}

/// Parsed command line: pin a file and/or a cascade position.
/// Accepts `--file <path>` or a bare path (Windows "Open with" passes a bare
/// path), plus `--x <f32>` / `--y <f32>`.
#[derive(Default)]
struct Args {
    file: Option<PathBuf>,
    startup: bool,
    x: Option<f32>,
    y: Option<f32>,
    rz: Option<f32>,
}

fn parse_args() -> Args {
    let mut a = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--file" => a.file = it.next().map(PathBuf::from),
            "--x" => a.x = it.next().and_then(|v| v.parse().ok()),
            "--y" => a.y = it.next().and_then(|v| v.parse().ok()),
            "--rz" => a.rz = it.next().and_then(|v| v.parse().ok()),
            "--startup" => a.startup = true,
            other => {
                let cand = PathBuf::from(other);
                if a.file.is_none() && cand.is_file() {
                    a.file = Some(cand);
                }
            }
        }
    }
    a
}

struct PopupIds {
    showhide: tray_icon::menu::MenuId,
    topmost: tray_icon::menu::MenuId,
    click: tray_icon::menu::MenuId,
    exit: tray_icon::menu::MenuId,
}

fn build_popup() -> (Menu, PopupIds) {
    let menu = Menu::new();
    let show = MenuItem::with_id("showhide", "Hide / Show picture", true, None);
    let top = MenuItem::with_id("topmost", "Toggle Topmost", true, None);
    let click = MenuItem::with_id("click", "Toggle Click-through", true, None);
    let sep = PredefinedMenuItem::separator();
    let exit = MenuItem::with_id("exit", "Exit PinPicture", true, None);
    let ids = PopupIds {
        showhide: show.id().clone(),
        topmost: top.id().clone(),
        click: click.id().clone(),
        exit: exit.id().clone(),
    };
    let _ = menu.append_items(&[&show, &top, &click, &sep, &exit]);
    (menu, ids)
}

struct PinApp {
    file: Option<PathBuf>,
    image: Option<PinImage>,

    // picture transform
    zoom: f32,
    pan: Vec2,
    rot: [f32; 3],
    flip_h: bool,
    flip_v: bool,
    opacity: f32,

    // window flags (authoritative copy lives in `flags`)
    topmost: bool,
    click_through: bool,
    locked: bool,
    shown: bool,
    warm_until: f64,
    ct_ready: f64,
    ct_applied: bool,
    level_sent: Option<bool>,
    movedrag: Option<((f32, f32), Pos2)>,
    sizdrag: Option<((f32, f32), Pos2, Vec2)>,
    cfg_key: Option<String>,
    anno_tool: u8,
    pen_w: f32,
    hl_w: f32,
    pen_col: Color32,
    hl_col: Color32,
    strokes: Vec<StrokeRec>,
    cur_stroke: Option<StrokeRec>,
    last_size: Option<Vec2>,

    // ui state
    bar_top: bool,
    bar_visible: bool,
 // explicit "button bar" toggle; forced on when no image
    settings_open: bool,
    about_open: bool,
    autostart: bool,
    autostart_err: Option<String>,
    pending_open: bool,
    last_outer: Option<Pos2>,
    spawn_pos: (f32, f32),

    // tray
    _tray: Option<TrayIcon>,
    flags: Arc<Mutex<Flags>>,
}

impl PinApp {
    fn new(cc: &eframe::CreationContext<'_>, args: Args, geom: Option<SavedGeom>) -> Self {
        let ctx = &cc.egui_ctx;

        // Use Segoe MDL2 Assets if present, for the toolbar glyphs
        if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\SegoeIcons.ttf") {
            let mut fonts = egui::FontDefinitions::default();
            fonts
                .font_data
                .insert("mdl2".to_owned(), Arc::new(egui::FontData::from_owned(bytes)));
            for fam in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts.families.entry(fam).or_default().push("mdl2".to_owned());
            }
            ctx.set_fonts(fonts);
        }
        ctx.style_mut_of(egui::Theme::Dark, |s| {
            s.visuals.panel_fill = Color32::TRANSPARENT;
            s.visuals.override_text_color = Some(Color32::WHITE);
        });

        let image = args.file.as_deref().and_then(|p| load_pin_image(ctx, p));
        if image.is_none() {
            if let Some(f) = args.file.as_ref() {
                eprintln!("pin image failed to load: {}", f.display());
            }
        }
        let spawn_pos = (args.x.unwrap_or(100.0), args.y.unwrap_or(100.0));

        let mut app = PinApp {
            file: args.file,
            image,
            zoom: 1.0,
            pan: Vec2::ZERO,
            rot: [0.0, 0.0, args.rz.unwrap_or(0.0)],
            flip_h: false,
            flip_v: false,
            opacity: 1.0,
            topmost: geom.map(|g| g.topmost).unwrap_or(true),
            click_through: geom.map(|g| g.click).unwrap_or(false),
            bar_top: true,
            bar_visible: false,

            locked: geom.map(|g| g.lock).unwrap_or(false),
            shown: false,
            warm_until: -1.0,
            ct_ready: -1.0,
            ct_applied: false,
            level_sent: None,
            movedrag: None,
            sizdrag: None,
            cfg_key: None,
            anno_tool: cfg_get_line("tool").and_then(|v| v.parse().ok()).unwrap_or(0),
            pen_w: cfg_get_line("pen").and_then(|v| v.parse().ok()).unwrap_or(2.5),
            hl_w: cfg_get_line("hl").and_then(|v| v.parse().ok()).unwrap_or(14.0),
            pen_col: cfg_get_line("penc")
                .and_then(|v| parse_hex_color(&v))
                .unwrap_or_else(|| Color32::from_rgb(20, 20, 20)),
            hl_col: cfg_get_line("hlc")
                .and_then(|v| parse_hex_color(&v))
                .unwrap_or_else(|| Color32::from_rgb(255, 235, 59)),
            strokes: Vec::new(),
            cur_stroke: None,
            last_size: None,
            settings_open: false,
            about_open: false,
            autostart: autostart_get(),
            autostart_err: None,
            pending_open: false,
            last_outer: None,
            spawn_pos,
            _tray: None,
            flags: Arc::new(Mutex::new(Flags {
                hidden: false,
                topmost: geom.map(|g| g.topmost).unwrap_or(true),
                click_through: geom.map(|g| g.click).unwrap_or(false),
            })),
        };

        app.cfg_key = app.file.as_ref().map(|f| f.to_string_lossy().into_owned());
        app.strokes = app
            .cfg_key
            .as_deref()
            .map(|k| load_strokes(k))
            .unwrap_or_default();

        // System tray: double-click shows/hides this pin, right-click menu.
        if let Some(icon) = tray_icon_from_ico() {
            let (menu, ids) = build_popup();
            let mut tooltip = String::from("PinPicture");
            if let Some(f) = app.file.as_ref().and_then(|f| f.file_name()) {
                tooltip = format!("PinPicture — {}", f.to_string_lossy());
            }
            let attrs = TrayIconAttributes {
                tooltip: Some(tooltip),
                icon: Some(icon),
                menu: Some(Box::new(menu)),
                menu_on_left_click: false,
                ..Default::default()
            };
            match TrayIcon::new(attrs) {
                Ok(t) => app._tray = Some(t),
                Err(e) => eprintln!("tray icon failed: {e}"),
            }

            // Dedicated polling thread so tray clicks work while the window is
            // hidden (a hidden window may not repaint, so ui() cannot poll).
            let ctx = ctx.clone();
            let flags = app.flags.clone();
            std::thread::spawn(move || loop {
                let mut busy = false;
                while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
                    match ev {
                        TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => {
                            // double-click = bring the pin back on top. "Minimize
                            // to tray" never hides the picture - it only stops the
                            // floating-on-top state; this re-pins it.
                            {
                                let mut f = flags.lock().unwrap();
                                f.hidden = false;
                                f.topmost = true;
                            }
                            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                        }
                        _ => {}
                    }
                    busy = true;
                }
                while let Ok(me) = MenuEvent::receiver().try_recv() {
                    let mut f = flags.lock().unwrap();
                    if me.id == ids.exit {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    } else if me.id == ids.showhide {
                        f.hidden = !f.hidden;
                        let h = f.hidden;
                        drop(f);
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(!h));
                    } else if me.id == ids.topmost {
                        f.topmost = !f.topmost;
                    } else if me.id == ids.click {
                        f.click_through = !f.click_through;
                    }
                    busy = true;
                }
                if busy {
                    ctx.request_repaint();
                }
                std::thread::sleep(Duration::from_millis(100));
            });
        }
        app
    }

    fn bar_open(&self) -> bool {
        // no picture yet -> bar is the way in; with a picture the bar is hidden
        // unless the user toggled it back (right-click menu / double-click)
        self.image.is_none() || self.bar_visible
    }

    fn set_zoom(&mut self, z: f32) {
        self.zoom = z.clamp(0.05, 40.0);
    }

    /// Remember this pin's spot/size/topmost in the cfg file next to the exe.
    fn save_now(&self) {
        let Some(key) = self.cfg_key.clone() else { return };
        if self.image.is_none() {
            return;
        }
        if let (Some(o), Some(sz)) = (self.last_outer, self.last_size) {
            let (top, ct) = {
                let f = self.flags.lock().unwrap();
                (f.topmost, f.click_through)
            };
            cfg_write(
                &key,
                SavedGeom { x: o.x, y: o.y, w: sz.x, h: sz.y, topmost: top, click: ct, lock: self.locked },
                true,
            );
        }
    }

    /// Unpin the current picture: the window stays, empty, with the button
    /// bar up so a new picture can be picked. The file on disk is untouched.
    fn remove_image(&mut self, ctx: &egui::Context) {
        // the selection is gone, so its annotation file goes with it
        if let Some(k) = self.cfg_key.as_deref() {
            if let Some(p) = anno_path(k) {
                let _ = std::fs::remove_file(p);
            }
        }
        self.file = None;
        self.image = None;
        self.strokes = Vec::new();
        self.cur_stroke = None;
        self.cfg_key = None;
        self.bar_visible = true;
        self.anno_tool = 0;
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
        cfg_clear_last();
        ctx.send_viewport_cmd(egui::ViewportCommand::Title("PinPicture".to_owned()));
        if let Some(t) = self._tray.as_mut() {
            let _ = t.set_tooltip(Some("PinPicture".to_owned()));
        }
    }

    fn open_dialog(&mut self, ctx: &egui::Context) {
        let Some(files) = rfd::FileDialog::new()
            .add_filter(
                "Picture files",
                &["png", "jpg", "jpeg", "gif", "bmp", "tif", "tiff", "webp"],
            )
            .pick_files()
        else {
            return;
        };
        if files.is_empty() {
            return;
        }
        self.file = Some(files[0].clone());
        self.image = load_pin_image(ctx, &files[0]);
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
        self.rot = [0.0, 0.0, 0.0];
        self.flip_h = false;
        self.flip_v = false;
        self.cfg_key = Some(files[0].to_string_lossy().into_owned());
        self.cur_stroke = None;
        self.strokes = load_strokes(&files[0].to_string_lossy());
        if let Some(g) = cfg_geom(&files[0].to_string_lossy()) {
            // this picture was pinned before: restore its remembered spot
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(Pos2 { x: g.x, y: g.y }));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2 { x: g.w, y: g.h }));
            self.flags.lock().unwrap().topmost = g.topmost;
            self.flags.lock().unwrap().click_through = g.click;
            self.locked = g.lock;
        }
        let name = files[0]
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "picture".to_owned());
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!("PinPicture — {name}")));
        if let Some(t) = self._tray.as_mut() {
            let _ = t.set_tooltip(Some(format!("PinPicture — {name}")));
        }
        // every extra selected picture opens its own pin window (own process)
        let (px, py) = self.last_outer.map(|p| (p.x, p.y)).unwrap_or(self.spawn_pos);
        let Ok(exe) = std::env::current_exe() else { return };
        for (i, extra) in files[1..].iter().enumerate() {
            let _ = std::process::Command::new(&exe)
                .arg("--file")
                .arg(extra)
                .arg("--x")
                .arg((px + 32.0 * (i + 1) as f32).to_string())
                .arg("--y")
                .arg((py + 32.0 * (i + 1) as f32).to_string())
                .spawn();
        }
    }
}

#[cfg(windows)]
mod scr {
    //! Cursor in PHYSICAL screen pixels — immune to egui's window-relative
    //! pointer bookkeeping, which self-cancels while we move the window.
    #[repr(C)]
    struct Pt { x: i32, y: i32 }
    extern "system" { fn GetCursorPos(p: *mut Pt) -> i32; }
    pub fn cursor() -> Option<(f32, f32)> {
        let mut pt = Pt { x: 0, y: 0 };
        if unsafe { GetCursorPos(&mut pt) } != 0 {
            Some((pt.x as f32, pt.y as f32))
        } else {
            None
        }
    }
}
#[cfg(not(windows))]
mod scr {
    pub fn cursor() -> Option<(f32, f32)> {
        None
    }
}

#[cfg(windows)]
mod win_taskbar {
    //! A pinned picture is a desktop item, not an app window: give the
    //! top-level window WS_EX_TOOLWINDOW so it never shows a taskbar button.
    //! The system-tray icon is its only presence in the taskbar area.
    use std::ffi::c_void;
    type HWND = *mut c_void;
    extern "system" {
        fn EnumWindows(lpEnumProc: extern "system" fn(HWND, isize) -> i32, lParam: isize) -> i32;
        fn GetWindowThreadProcessId(hwnd: HWND, lpdwProcessId: *mut u32) -> u32;
        fn IsWindowVisible(hwnd: HWND) -> i32;
        fn GetWindowTextLengthW(hwnd: HWND) -> i32;
        fn GetWindowTextW(hwnd: HWND, buf: *mut u16, max: i32) -> i32;
        fn GetWindowLongPtrW(hwnd: HWND, nIndex: i32) -> isize;
        fn SetWindowLongPtrW(hwnd: HWND, nIndex: i32, dwNewLong: isize) -> isize;
        fn SetWindowPos(hwnd: HWND, insert_after: HWND, x: i32, y: i32, w: i32, h: i32, flags: u32) -> i32;
        fn CallWindowProcW(prev: isize, hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> isize;
    }
    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_FRAMECHANGED: u32 = 0x0020;

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(hwnd: HWND, attr: u32, val: *const u32, len: u32) -> i32;
    }

    const WS_EX_TRANSPARENT: isize = 0x0020;
    const WS_EX_LAYERED: isize = 0x0008_0000;
    const LWA_ALPHA: u32 = 0x0002;

    #[link(name = "user32")]
    extern "system" {
        fn SetLayeredWindowAttributes(hwnd: HWND, cr_key: u32, b_alpha: u8, flags: u32) -> i32;
    }

    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    const GWLP_WNDPROC: i32 = -6;
    const WM_NCHITTEST: u32 = 0x0084;
    const HTTRANSPARENT: isize = -1;
    /// click-through state, checked by the window proc below
    static CT_ON: AtomicBool = AtomicBool::new(false);
    static PREV_PROC: AtomicIsize = AtomicIsize::new(0);
    /// HWND of the styled pin window (set by the style hook once found)
    static SUB_HWND: AtomicIsize = AtomicIsize::new(0);

    /// Click-through, applied the proven way: the WS_EX_LAYERED+WS_EX_TRANSPARENT
    /// pair with LWA_ALPHA. Returns false if the window handle isn't known yet
    /// (caller should retry next frame). Doing this AFTER the window has shown
    /// and presented frames is what avoids the blank-layered-surface trap.
    pub fn set_passthrough(on: bool) -> bool {
        let h = SUB_HWND.load(Ordering::Relaxed);
        if h == 0 {
            return false;
        }
        unsafe {
            let hwnd = h as HWND;
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let want = if on {
                (ex | WS_EX_TRANSPARENT | WS_EX_LAYERED) & !0x0004_0000
            } else {
                ex & !(WS_EX_TRANSPARENT | WS_EX_LAYERED)
            };
            if ex != want {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, want);
                if on && (ex & WS_EX_LAYERED) == 0 {
                    SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
                }
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
        }
        true
    }

    /// Mouse pass-through, emulated: WS_EX_LAYERED (which winit insists on
    /// pairing with WS_EX_TRANSPARENT) blanks the GL presentation, and on
    /// this machine WS_EX_TRANSPARENT alone does not forward the clicks.
    /// Answering WM_NCHITTEST with HTTRANSPARENT hands the mouse to whatever
    /// window is underneath, no layered styles involved.
    unsafe extern "system" fn hit_test(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> isize {
        if msg == WM_NCHITTEST && CT_ON.load(Ordering::Relaxed) {
            return HTTRANSPARENT;
        }
        CallWindowProcW(PREV_PROC.load(Ordering::Relaxed), hwnd, msg, wparam, lparam)
    }

    extern "system" fn each(hwnd: HWND, lparam: isize) -> i32 {
        let _ = lparam;
        let mut pid: u32 = 0;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        // Filter by our title prefix: the tray helper (untitled) and the GL/IME
        // dummies would otherwise race through first. IsWindowVisible must NOT
        // gate this — we deliberately start the window hidden (with_visible(false)).
        let mut buf = [0u16; 64];
        let n = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), 64) };
        if pid != std::process::id() || n == 0 {
            return 1;
        }
        let end = buf.iter().take(n as usize).position(|&c| c == 0).unwrap_or(n as usize);
        let title = String::from_utf16_lossy(&buf[..end]);
        if !title.starts_with("PinPicture") {
            return 1;
        }
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            // 0x00040000 doubles as WS_EX_APPWINDOW, which the shell honours
            // EVEN for tool windows — winit sets it, and it FORCES a taskbar
            // button (that's the one we kept seeing). Clear it, set tool-window.
            // also own WS_EX_TRANSPARENT: winit only applies the builder's
            // passthrough once on the hidden window and our write can clobber
            // it, and eframe never re-sends an unchanged value — click-through
            // must survive startup, so the style hook keeps the bit itself
            // ...and never keep WS_EX_LAYERED: winit adds it together with
            // WS_EX_TRANSPARENT when applying mouse passthrough, and a GL
            // window under plain LWA layered redirection can present an empty
            // surface (the "blank pin until you toggle click-through" bug).
            // Hit-test pass-through works with WS_EX_TRANSPARENT alone.
            // only the taskbar-button bits are owned here; TRANSPARENT/LAYERED
            // belong to set_passthrough (they must survive once applied: the
            // LAYERED+TRANSPARENT pair is what gives real click-through)
            let want = (ex & !0x0004_0000) | WS_EX_TOOLWINDOW;
            SUB_HWND.store(hwnd as isize, Ordering::Relaxed);
            if PREV_PROC.load(Ordering::Relaxed) == 0 {
                PREV_PROC.store(SetWindowLongPtrW(hwnd, GWLP_WNDPROC, hit_test as isize), Ordering::Relaxed);
            }
            if ex != want {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, want);
                SetWindowPos(hwnd, std::ptr::null_mut(), 0, 0, 0, 0,
                    SWP_NOSIZE | SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
            }
            // no DWM non-client frame/shadow either — the picture floats with no
            // visible border of any kind (DWMWA_NCRENDERING_POLICY=DWMNCRP_DISABLED)
            let policy: u32 = 1;
            DwmSetWindowAttribute(hwnd, 2, &policy, 4);
        }
        0 // stop: the titled top-level window of this (one-window) process
    }

    /// Returns true once the style (incl. the click-through bit) is applied.
    pub fn hide_from_taskbar(click_through: bool) -> bool {
        CT_ON.store(click_through, Ordering::Relaxed);
        let r = unsafe { EnumWindows(each, 0) };
        r == 0
    }
}
#[cfg(not(windows))]
mod win_taskbar {
    pub fn hide_from_taskbar(_click_through: bool) -> bool {
        true
    }
    pub fn set_passthrough(_on: bool) -> bool {
        true
    }
}

impl eframe::App for PinApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // last word on geometry when the pin closes cleanly
        self.save_now();
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // fully transparent GL clear: no black backdrop behind 3D-rotated pins
        [0.0, 0.0, 0.0, 0.0]
    }
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        // sync window flags (tray thread is authoritative); a change seen
        // here came from the tray menu, so persist it too
        let flags_changed = {
            let f = self.flags.lock().unwrap();
            let changed = self.topmost != f.topmost || self.click_through != f.click_through;
            self.topmost = f.topmost;
            self.click_through = f.click_through;
            changed
        };
        if flags_changed && !self.movedrag.is_some() && !self.sizdrag.is_some() {
            self.save_now();
        }



        // Click-through (WS_EX_LAYERED + WS_EX_TRANSPARENT with LWA_ALPHA) is
        // applied directly and only after the window has been presenting real
        // frames: doing it at creation time left the layered redirection
        // surface empty (the blank-pin bug), while applying it once the GL
        // surface is live is the old in-session toggle path that always worked.
        let tnow = ctx.input(|i| i.time);
        if self.ct_ready < 0.0 && tnow > 0.9 {
            self.ct_ready = tnow;
        }
        // Only touch the window level when it actually changes. Sending this
        // every frame makes winit generate a window event every frame, which
        // kept idle pins repainting at 60 fps forever (~15% of a core each).
        let want_top = self.topmost;
        if self.level_sent != Some(want_top) {
            self.level_sent = Some(want_top);
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if want_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            }));
        }
        {
            let vrc = ctx.input(|i| (i.viewport().outer_rect.map(|r| r.min), i.viewport().inner_rect.map(|r| r.size())));
            self.last_outer = vrc.0;
            self.last_size = vrc.1;
        }

        // a pin has no taskbar button: only the tray icon. Re-assert EVERY
        // frame (not one-shot): the styled HWND can be replaced shortly after
        // startup, and a one-shot hook races that and leaves the final window
        // with a taskbar button (cost: one EnumWindows pass, ~µs).
        win_taskbar::hide_from_taskbar(self.click_through);
        if !self.shown {
            self.shown = true;
        }
        let ct_live = self.ct_ready > 0.0 && self.click_through;
        if ct_live != self.ct_applied && win_taskbar::set_passthrough(ct_live) {
            self.ct_applied = ct_live;
        }

        // static pictures produce no animation ticks: pump the redraw for a
        // short while after startup so the first real frame presents after
        // the window becomes visible even if nothing ever touches the mouse
        let tnow = ctx.input(|i| i.time);
        if self.warm_until < 0.0 {
            self.warm_until = tnow + 3.0;
        } else if tnow < self.warm_until {
            ctx.request_repaint();
        }

        // idle poll keeps tray responsive
        ctx.request_repaint_after(Duration::from_millis(400));

        // advance gif animation
        if let Some(im) = self.image.as_mut() {
            if im.frames.len() > 1 {
                let now = ctx.input(|i| i.time);
                if now >= im.next_at {
                    im.cur = (im.cur + 1) % im.frames.len();
                    im.tex.set(im.frames[im.cur].img.clone(), TextureOptions::LINEAR);
                    im.next_at = now + im.current_dur().as_secs_f64();
                }
                ctx.request_repaint_after(im.current_dur().min(Duration::from_millis(400)));
            }
        }

        // ---- content: the pinned picture ----
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(Color32::TRANSPARENT))
            .show(ui, |ui| {
                let rect = ui.max_rect();
                let mut resp = ui.interact(
                    rect,
                    ui.id().with("content"),
                    Sense::click_and_drag(),
                );
                if self.anno_tool != 0 {
                    resp = resp.on_hover_cursor(egui::CursorIcon::Crosshair);
                }
                // drag the picture anywhere to move the pin (absolute cursor
                // tracking: GetCursorPos delta / ppp, immune to window motion)
                // ---- annotation ink takes the drag when a tool is armed ----
                if resp.drag_started() && self.anno_tool != 0 && self.image.is_some() {
                    if let Some(pp) = resp.interact_pointer_pos() {
                        let color = if self.anno_tool == 2 {
                            let a = self.hl_col.to_array();
                            Color32::from_rgba_unmultiplied(a[0], a[1], a[2], HL_ALPHA)
                        } else {
                            self.pen_col
                        };
                        self.cur_stroke = Some(StrokeRec {
                            tool: self.anno_tool,
                            width: if self.anno_tool == 2 { self.hl_w } else { self.pen_w },
                            color,
                            pts: vec![self.unproject(rect, pp)],
                        });
                    }
                }
                if self.cur_stroke.is_some() && resp.dragged() {
                    if let (Some(pp), Some(cs)) = (resp.interact_pointer_pos(), self.cur_stroke.as_ref()) {
                        let np = self.unproject(rect, pp);
                        let (lx, ly) = cs.pts[cs.pts.len() - 1];
                        let far = (np.0 - lx).hypot(np.1 - ly) > 0.004;
                        if far {
                            if let Some(cs) = self.cur_stroke.as_mut() {
                                cs.pts.push(np);
                            }
                        }
                    }
                }
                if resp.drag_started() {
                    if !self.locked && self.cur_stroke.is_none() {
                        let gp = scr::cursor();
                        let op = ctx.input(|i| i.viewport().outer_rect.map(|r| r.min));
                        if let (Some(g), Some(o)) = (gp, op) {
                            self.movedrag = Some((g, o));
                        }
                    }
                }
                if resp.dragged() && self.cur_stroke.is_none() {
                    if self.movedrag.is_none() && !self.locked {
                        let gp = scr::cursor();
                        let op = ctx.input(|i| i.viewport().outer_rect.map(|r| r.min));
                        if let (Some(g), Some(o)) = (gp, op) {
                            self.movedrag = Some((g, o));
                        }
                    }
                    if let Some(((g0x, g0y), op0)) = self.movedrag {
                        if let Some((gx, gy)) = scr::cursor() {
                            let ppp = ctx.input(|i| i.pixels_per_point()).max(0.5);
                            let d = Vec2::new((gx - g0x) / ppp, (gy - g0y) / ppp);
                            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(Pos2 {
                                x: op0.x + d.x,
                                y: op0.y + d.y,
                            }));
                        }
                    }
                } else if !ctx.input(|i| i.pointer.button_down(egui::PointerButton::Primary)) {
                    if let Some(cs) = self.cur_stroke.take() {
                        if cs.pts.len() >= 2 {
                            self.strokes.push(cs);
                            if let Some(key) = &self.cfg_key {
                                save_strokes(key, &self.strokes);
                            }
                        }
                    }
                    if self.movedrag.take().is_some() {
                        self.save_now();
                    }
                }
                if resp.double_clicked() && self.anno_tool == 0 {
                    self.bar_visible = !self.bar_visible;
                }
                let zd = ui.input(|i| i.zoom_delta());
                if (zd - 1.0).abs() > f32::EPSILON && resp.hovered() {
                    let m = ui.input(|i| i.pointer.hover_pos()).unwrap_or(rect.center());
                    let old = self.zoom;
                    let new = (old * zd).clamp(0.05, 40.0);
                    let rel = m - rect.center() - self.pan;
                    self.pan = self.pan + rel - rel * (new / old);
                    self.zoom = new;
                }
                if self.image.is_none() {
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            egui::RichText::new("No picture pinned — Open or right-click for menu")
                                .size(13.0)
                                .color(Color32::from_white_alpha(200)),
                        )
                    });
                }
                self.draw_picture(ui, rect);
                self.draw_strokes(ui, rect);
                // right-click anywhere on the picture = the whole control menu
                resp.context_menu(|ui| {
                    self.context_menu(ui);
                });
            });

        if std::mem::take(&mut self.pending_open) {
            self.open_dialog(&ctx);
        }

        let win_w = ctx.input(|i| i.viewport().inner_rect.map(|r| r.width())).unwrap_or(640.0);

        // ---- title bar: only when no picture loaded, or explicitly toggled on
        if self.bar_open() {
            let bar_w = win_w - 20.0;
            egui::Area::new(egui::Id::new("pinbar"))
                .anchor(
                    if self.bar_top { Align2::CENTER_TOP } else { Align2::CENTER_BOTTOM },
                    [0.0, if self.bar_top { 6.0 } else { -6.0 }],
                )
                .order(egui::Order::Foreground)
                .show(&ctx, |ui| {
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(24, 24, 24, 150))
                        .corner_radius(14.0)
                        .inner_margin(egui::Margin::symmetric(8, 4))
                        .show(ui, |ui| {
                            ui.set_min_size(Vec2::new(bar_w, BAR_H));
                            // drag rect goes BEHIND the buttons: dragging empty bar
                            // space moves the window, buttons keep their clicks
                            let rect = Rect::from_min_size(ui.cursor().min, Vec2::new(bar_w, BAR_H));
                            let drag = ui.interact(rect, ui.id().with("bardrag"), Sense::drag());
                            if drag.dragged() && !self.locked {
                                if let Some(op) =
                                    ctx.input(|i| i.viewport().outer_rect.map(|r| r.min))
                                {
                                    let d = drag.drag_delta();
                                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(
                                        Pos2 { x: op.x + d.x, y: op.y + d.y },
                                    ));
                                }
                            }
                            self.draw_bar(ui, bar_w);
                        });
                });
        }

        // ---- resize from any edge or corner (invisible strips, no red dot) ----
        {
            let (vw, vh) = ctx
                .input(|i| i.viewport().inner_rect.map(|r| (r.width(), r.height())))
                .unwrap_or((640.0, 480.0));
            const E: f32 = 14.0;
            const MIN_W: f32 = 80.0;
            const MIN_H: f32 = 60.0;
            // (anchor, size, code, cursor) — codes: 0 tl 1 tr 2 bl 3 br 4 top 5 bot 6 left 7 right
            let strips: [(Align2, Vec2, u8, egui::CursorIcon); 8] = [
                (Align2::LEFT_TOP, Vec2::splat(2.0 * E), 0, egui::CursorIcon::ResizeNorthWest),
                (Align2::RIGHT_TOP, Vec2::splat(2.0 * E), 1, egui::CursorIcon::ResizeNorthEast),
                (Align2::LEFT_BOTTOM, Vec2::splat(2.0 * E), 2, egui::CursorIcon::ResizeSouthWest),
                (Align2::RIGHT_BOTTOM, Vec2::splat(2.0 * E), 3, egui::CursorIcon::ResizeSouthEast),
                (Align2::CENTER_TOP, Vec2::new((vw - 4.0 * E).max(10.0), E), 4, egui::CursorIcon::ResizeNorth),
                (Align2::CENTER_BOTTOM, Vec2::new((vw - 4.0 * E).max(10.0), E), 5, egui::CursorIcon::ResizeSouth),
                (Align2::LEFT_CENTER, Vec2::new(E, (vh - 4.0 * E).max(10.0)), 6, egui::CursorIcon::ResizeWest),
                (Align2::RIGHT_CENTER, Vec2::new(E, (vh - 4.0 * E).max(10.0)), 7, egui::CursorIcon::ResizeEast),
            ];
            for (n, (anchor, size, code, icon)) in strips.into_iter().enumerate() {
                egui::Area::new(egui::Id::new(("edgestrip", n)))
                    .anchor(anchor, [0.0, 0.0])
                    .order(egui::Order::Foreground)
                    .show(&ctx, |ui| {
                        let (_r, resp) = ui.allocate_exact_size(size, Sense::drag());
                        if resp.hovered() {
                            ctx.set_cursor_icon(icon);
                        }
                        if resp.dragged() && !self.locked {
                            if self.sizdrag.is_none() {
                                // capture base on the first drag frame: drag_started()
                                // is unreliable on freshly allocated Area responses
                                let gp = scr::cursor();
                                let st = ctx.input(|i| (
                                    i.viewport().outer_rect.map(|r| r.min),
                                    i.viewport().inner_rect.map(|r| r.size()),
                                ));
                                if let (Some(g), (Some(o), Some(v))) = (gp, st) {
                                    self.sizdrag = Some((g, o, v));
                                }
                            }
                            let d = if let Some(((g0x, g0y), _o0, _s0)) = self.sizdrag {
                                if let Some((gx, gy)) = scr::cursor() {
                                    let ppp = ctx.input(|i| i.pixels_per_point()).max(0.5);
                                    Some(Vec2::new((gx - g0x) / ppp, (gy - g0y) / ppp))
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            let bases = self.sizdrag.map(|(_, o, v)| (o, v));
                            if let (Some(d), Some((o, s))) = (d, bases) {
                                // leading edges shrink / trailing edges grow, both
                                // honouring the minimum window size
                                let ldx = d.x.min(s.x - MIN_W); // left edge
                                let ldy = d.y.min(s.y - MIN_H); // top edge
                                let rdx = d.x.max(MIN_W - s.x); // right edge
                                let rdy = d.y.max(MIN_H - s.y); // bottom edge
                                let (pt, sz) = match code {
                                    0 => (Pos2::new(o.x + ldx, o.y + ldy), Vec2::new(s.x - ldx, s.y - ldy)),
                                    1 => (Pos2::new(o.x, o.y + ldy), Vec2::new(s.x + rdx, s.y - ldy)),
                                    2 => (Pos2::new(o.x + ldx, o.y), Vec2::new(s.x - ldx, s.y + rdy)),
                                    3 => (o, Vec2::new(s.x + rdx, s.y + rdy)),
                                    4 => (Pos2::new(o.x, o.y + ldy), Vec2::new(s.x, s.y - ldy)),
                                    5 => (o, Vec2::new(s.x, s.y + rdy)),
                                    6 => (Pos2::new(o.x + ldx, o.y), Vec2::new(s.x - ldx, s.y)),
                                    _ => (o, Vec2::new(s.x + rdx, s.y)),
                                };
                                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(sz));
                                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(pt));
                            }
                        } else if !ctx.input(|i| i.pointer.button_down(egui::PointerButton::Primary)) {
                            if self.sizdrag.take().is_some() {
                                self.save_now();
                            }
                        }
                    });
            }
        }

        // ---- settings panel (opened from the button bar) ----
        if self.settings_open && self.bar_open() {
            egui::Area::new(egui::Id::new("pinsettings"))
                .anchor(
                    if self.bar_top { Align2::LEFT_BOTTOM } else { Align2::LEFT_TOP },
                    [10.0, if self.bar_top { -48.0 } else { 48.0 }],
                )
                .order(egui::Order::Foreground)
                .show(&ctx, |ui| {
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(24, 24, 24, 180))
                        .corner_radius(12.0)
                        .inner_margin(egui::Margin::same(10))
                        .show(ui, |ui| {
                            ui.set_width(150.0);
                            ui.label("Rotation");
                            for (i, name) in ["X", "Y", "Z"].iter().enumerate() {
                                let r = ui
                                    .add(egui::Slider::new(&mut self.rot[i], -180.0..=180.0).text(*name));
                                if r.double_clicked() {
                                    self.rot[i] = 0.0;
                                }
                            }
                            ui.horizontal(|ui| {
                                if ui.selectable_label(self.flip_h, "Flip H").clicked() {
                                    self.flip_h = !self.flip_h;
                                }
                                if ui.selectable_label(self.flip_v, "Flip V").clicked() {
                                    self.flip_v = !self.flip_v;
                                }
                            });
                            if ui.checkbox(&mut self.autostart, "Auto Start").changed() {
                                self.autostart_err = autostart_set(self.autostart).err();
                            }
                            if let Some(err) = &self.autostart_err {
                                ui.colored_label(Color32::LIGHT_RED, err);
                            }
                        });
                });
        }

        // ---- about ----
        if self.about_open {
            let resp = egui::Area::new(egui::Id::new("pinabout"))
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .order(egui::Order::Foreground)
                .show(&ctx, |ui| {
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(33, 32, 32, 200))
                        .corner_radius(10.0)
                        .inner_margin(egui::Margin::same(16))
                        .show(ui, |ui| {
                            ui.label(egui::RichText::new("PinPicture v 1.9.7 (Rust port)").size(18.0));
                            ui.label("Pin any picture to the desktop");
                            ui.label("Original: vhanla — https://github.com/vhanla/PinPicture");
                            ui.label("Right-click picture for the menu · drag with the bar · Ctrl+wheel zoom");
                            ui.label("Annotate: pen & highlighter — saved next to the exe, image untouched");
                        });
                })
                .response;
            if resp.clicked() {
                self.about_open = false;
            }
        }
    }
}

impl PinApp {
    /// Right-click menu over the picture: everything the bar can do.
    fn context_menu(&mut self, ui: &mut egui::Ui) {
        if ui.button("Open Picture(s)…").clicked() {
            self.pending_open = true;
            ui.close();
        }
        ui.menu_button("Zoom", |ui| {
            if ui.button("Zoom in").clicked() {
                let z = self.zoom * 1.25;
                self.set_zoom(z);
                ui.close();
            }
            if ui.button("Zoom out").clicked() {
                let z = self.zoom / 1.25;
                self.set_zoom(z);
                ui.close();
            }
            if ui.button("Reset").clicked() {
                self.zoom = 1.0;
                self.pan = Vec2::ZERO;
                ui.close();
            }
            ui.label(format!("{:.0}%", self.zoom * 100.0));
        });
        ui.menu_button("Rotate", |ui| {
            for (i, name) in ["X", "Y", "Z"].iter().enumerate() {
                let r = ui.add(egui::Slider::new(&mut self.rot[i], -180.0..=180.0).text(*name));
                if r.double_clicked() {
                    self.rot[i] = 0.0;
                }
            }
            ui.horizontal(|ui| {
                if ui.selectable_label(self.flip_h, "Flip H").clicked() {
                    self.flip_h = !self.flip_h;
                }
                if ui.selectable_label(self.flip_v, "Flip V").clicked() {
                    self.flip_v = !self.flip_v;
                }
            });
        });
        if ui
            .add(egui::Slider::new(&mut self.opacity, 0.05..=1.0).text("Alpha"))
            .double_clicked()
        {
            self.opacity = 1.0;
        }
        ui.menu_button("Annotate", |ui| {
            ui.horizontal(|ui| {
                for (t, name) in [(0u8, "None"), (1, "Pen"), (2, "Highlight")] {
                    if ui.selectable_label(self.anno_tool == t, name).clicked() {
                        self.anno_tool = t;
                        cfg_set_line("tool", &(t as u32).to_string());
                        ui.close();
                    }
                }
            });
            let mut pw = self.pen_w;
            if ui.add(egui::Slider::new(&mut pw, 1.0..=12.0).text("Pen width")).changed() {
                self.pen_w = pw;
                cfg_set_line("pen", &format!("{:.1}", pw));
            }
            let mut hlw = self.hl_w;
            if ui.add(egui::Slider::new(&mut hlw, 4.0..=60.0).text("Highlight width")).changed() {
                self.hl_w = hlw;
                cfg_set_line("hl", &format!("{:.1}", hlw));
            }
            ui.horizontal(|ui| {
                ui.label("Pen color");
                let a = self.pen_col.to_array();
                let mut rgb = [a[0], a[1], a[2]];
                if egui::color_picker::color_edit_button_srgb(ui, &mut rgb).changed() {
                    self.pen_col = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
                    cfg_set_line("penc", &color_hex(self.pen_col));
                }
            });
            ui.horizontal(|ui| {
                ui.label("Highlight color");
                let a = self.hl_col.to_array();
                let mut rgb = [a[0], a[1], a[2]];
                if egui::color_picker::color_edit_button_srgb(ui, &mut rgb).changed() {
                    self.hl_col = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
                    cfg_set_line("hlc", &color_hex(self.hl_col));
                }
            });
            if ui.button("Undo stroke").clicked() {
                if !self.strokes.is_empty() {
                    self.strokes.pop();
                    if let Some(key) = &self.cfg_key {
                        save_strokes(key, &self.strokes);
                    }
                }
            }
            if ui.button("Clear annotations").clicked() {
                self.strokes.clear();
                if let Some(key) = &self.cfg_key {
                    save_strokes(key, &self.strokes);
                }
            }
            if self.anno_tool != 0 {
                ui.label("Drag on the picture to draw.");
            } else {
                ui.label("Pick a tool, then drag to draw.");
            }
        });
        if ui.checkbox(&mut self.topmost, "Topmost").changed() {
            self.flags.lock().unwrap().topmost = self.topmost;
            self.save_now();
        }
        if ui.checkbox(&mut self.click_through, "Click-through").changed() {
            self.flags.lock().unwrap().click_through = self.click_through;
            self.save_now();
        }
        ui.checkbox(&mut self.bar_visible, "Button bar");
        if ui.checkbox(&mut self.locked, "Lock Position").changed() {
            self.save_now();
        }
        if ui.checkbox(&mut self.autostart, "Auto Start on logon").changed() {
            self.autostart_err = autostart_set(self.autostart).err();
        }
        if let Some(err) = &self.autostart_err {
            ui.colored_label(Color32::LIGHT_RED, err);
        }
        if self.image.is_some() && ui.button("Remove image").clicked() {
            let c = ui.ctx().clone();
            self.remove_image(&c);
            ui.close();
        }
        ui.separator();
        if ui.button("About…").clicked() {
            self.about_open = true;
            ui.close();
        }
        if ui.button("Close PinPicture").clicked() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            ui.close();
        }
    }

    fn draw_bar(&mut self, ui: &mut egui::Ui, bar_w: f32) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(4.0, 0.0);
            if glyph_button(ui, G_BARFLIP, "Switch bar top/bottom").clicked() {
                self.bar_top = !self.bar_top;
            }
            if glyph_button(ui, G_INFO, "About this tool").clicked() {
                self.about_open = !self.about_open;
            }
            ui.add_space(8.0);
            let a = ui.add_sized(
                [130.0, 24.0],
                egui::Slider::new(&mut self.opacity, 0.05..=1.0).show_value(false),
            );
            if a.on_hover_text("Transparency level (double-click = 100%)").double_clicked() {
                self.opacity = 1.0;
            }
            // push the right-hand button group to the right end of the bar
            let used = ui.min_rect().width();
            let right_n = 6.0;
            let pad = (bar_w - 16.0 - used - right_n * 34.0).max(0.0);
            ui.add_space(pad);
            if glyph_button(ui, G_OPEN, "Open Picture(s)").clicked() {
                self.pending_open = true;
            }
            if glyph_button(ui, G_SETTINGS, "Rotation & settings").clicked() {
                self.settings_open = !self.settings_open;
            }
            if glyph_button(ui, G_CLICK, "Click-through (alt-tab back to restore clicks)").clicked() {
                self.click_through = !self.click_through;
                self.flags.lock().unwrap().click_through = self.click_through;
            }
            let pin_hint = if self.topmost { "TopMost: on" } else { "TopMost: off" };
            if glyph_button(ui, if self.topmost { G_PIN_ON } else { G_PIN_OFF }, pin_hint).clicked() {
                self.topmost = !self.topmost;
                self.flags.lock().unwrap().topmost = self.topmost;
            }
            if glyph_button(ui, G_CLOSE, "Close PinPicture").clicked() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
        });
    }

    /// Shrink factor so a tilted picture stays inside the window (1.0 = none):
    /// measure the projected spread of the four corners at base zoom.
    fn rot_fit(&self, rect: Rect) -> f32 {
        let (rx, ry, rz) = (
            self.rot[0].to_radians(),
            self.rot[1].to_radians(),
            self.rot[2].to_radians(),
        );
        if rx.abs() + ry.abs() + rz.abs() <= 0.01 {
            return 1.0;
        }
        let (sx, cx) = rx.sin_cos();
        let (sy, cy) = ry.sin_cos();
        let (sz, cz) = rz.sin_cos();
        let (mut ax, mut ay) = (1e-6f32, 1e-6f32);
        let (hw0, hh0) = (rect.width() / 2.0, rect.height() / 2.0);
        for &(fx, fy) in &[(0.0f32, 0.0f32), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
            let x = (fx * 2.0 - 1.0) * hw0;
            let y = (fy * 2.0 - 1.0) * hh0;
            let y1 = y * cx;
            let z1 = y * sx;
            let x2 = x * cy + z1 * sy;
            let z2 = -x * sy + z1 * cy;
            let x3 = x2 * cz - y1 * sz;
            let y3 = x2 * sz + y1 * cz;
            let fp = PERSPECTIVE / (PERSPECTIVE - z2).max(80.0);
            ax = ax.max((x3 * fp).abs());
            ay = ay.max((y3 * fp).abs());
        }
        ((rect.width() / 2.0) / ax)
            .min((rect.height() / 2.0) / ay)
            .min(1.0)
    }

    /// Invert draw_picture's point transform: window position -> normalized
    /// picture coords. The rotation is orthonormal so the screen projection is
    /// a plain 2x2; the perspective divisor is recovered by fixed-point
    /// iteration (its depth term is small, so 4 steps converge hard).
    fn unproject(&self, rect: Rect, pos: Pos2) -> (f32, f32) {
        let c = rect.center() + self.pan;
        let (rx, ry, rz) = (
            self.rot[0].to_radians(),
            self.rot[1].to_radians(),
            self.rot[2].to_radians(),
        );
        let (sx, cx) = rx.sin_cos();
        let (sy, cy) = ry.sin_cos();
        let (sz, cz) = rz.sin_cos();
        let k = self.rot_fit(rect);
        let hw = rect.width() * self.zoom * k / 2.0;
        let hh = rect.height() * self.zoom * k / 2.0;
        let ox = pos.x - c.x;
        let oy = pos.y - c.y;
        let (a11, a12) = (cy * cz, sx * sy * cz - cx * sz);
        let (a21, a22) = (cy * sz, sx * sy * sz + cx * cz);
        let det = a11 * a22 - a12 * a21;
        if det.abs() < 1e-6 || hw.abs() < 1e-6 || hh.abs() < 1e-6 {
            // degenerate (edge-on) tilt: plain inverse is the best there is
            let fx = ((ox / hw + 1.0) / 2.0).clamp(-0.5, 1.5);
            let fy = ((oy / hh + 1.0) / 2.0).clamp(-0.5, 1.5);
            return (fx, fy);
        }
        let (mut x, mut y, mut f) = (ox / hw, oy / hh, 1.0f32);
        for _ in 0..4 {
            let (dx, dy) = (x * hw, y * hh);
            let z2 = -dx * sy + dy * sx * cy;
            f = PERSPECTIVE / (PERSPECTIVE - z2).max(80.0);
            let (ix, iy) = (ox / f, oy / f);
            x = (a22 * ix - a12 * iy) / det / hw;
            y = (-a21 * ix + a11 * iy) / det / hh;
        }
        let fx = ((x + 1.0) / 2.0).clamp(-0.5, 1.5);
        let fy = ((y + 1.0) / 2.0).clamp(-0.5, 1.5);
        (fx, fy)
    }

    /// Ink the annotation strokes on top of the picture, using exactly the
    /// same projection so they ride zoom / pan / rotation with the image.
    fn draw_strokes(&self, ui: &mut egui::Ui, rect: Rect) {
        if self.strokes.is_empty() && self.cur_stroke.is_none() {
            return;
        }
        let c = rect.center() + self.pan;
        let (rx, ry, rz) = (
            self.rot[0].to_radians(),
            self.rot[1].to_radians(),
            self.rot[2].to_radians(),
        );
        let (sx, cx) = rx.sin_cos();
        let (sy, cy) = ry.sin_cos();
        let (sz, cz) = rz.sin_cos();
        let k = self.rot_fit(rect);
        let hw = rect.width() * self.zoom * k / 2.0;
        let hh = rect.height() * self.zoom * k / 2.0;
        let project = |fx: f32, fy: f32| -> Pos2 {
            let x = (fx * 2.0 - 1.0) * hw;
            let y = (fy * 2.0 - 1.0) * hh;
            let y1 = y * cx;
            let z1 = y * sx;
            let x2 = x * cy + z1 * sy;
            let z2 = -x * sy + z1 * cy;
            let x3 = x2 * cz - y1 * sz;
            let y3 = x2 * sz + y1 * cz;
            let f = PERSPECTIVE / (PERSPECTIVE - z2).max(80.0);
            Pos2 {
                x: c.x + x3 * f,
                y: c.y + y3 * f,
            }
        };
        let mut ink = |st: &StrokeRec| {
            let w = (st.width * self.zoom * k).max(0.5);
            if st.pts.len() < 2 {
                if let Some(&(fx, fy)) = st.pts.first() {
                    ui.painter().circle_filled(project(fx, fy), w * 0.5, st.color);
                }
                return;
            }
            let pts: Vec<Pos2> = st.pts.iter().map(|&(fx, fy)| project(fx, fy)).collect();
            // open polyline stroked with the tool color/width (0.37: PathShape::line)
            ui.painter().add(egui::epaint::PathShape::line(
                pts,
                egui::Stroke::new(w, st.color),
            ));
        };
        for st in &self.strokes {
            ink(st);
        }
        if let Some(cs) = &self.cur_stroke {
            ink(cs);
        }
    }
    fn draw_picture(&self, ui: &mut egui::Ui, rect: Rect) {
        let Some(im) = self.image.as_ref() else { return };
        let c = rect.center() + self.pan;
        let (rx, ry, rz) = (
            self.rot[0].to_radians(),
            self.rot[1].to_radians(),
            self.rot[2].to_radians(),
        );
        let (sx, cx) = rx.sin_cos();
        let (sy, cy) = ry.sin_cos();
        let (sz, cz) = rz.sin_cos();
        // shrink a tilted picture so its corners stay inside the window
        let k = self.rot_fit(rect);
        let hw = (rect.width() * self.zoom * k / 2.0).max(1.0);
        let hh = (rect.height() * self.zoom * k / 2.0).max(1.0);

        const N: usize = 10; // warp grid resolution
        let mut mesh = egui::Mesh::default();
        mesh.texture_id = im.tex.id();
        let tint = Color32::from_white_alpha((self.opacity * 255.0) as u8);
        for gy in 0..=N {
            for gx in 0..=N {
                let fx = gx as f32 / N as f32;
                let fy = gy as f32 / N as f32;
                let x = (fx * 2.0 - 1.0) * hw;
                let y = (fy * 2.0 - 1.0) * hh;
                // rotate around X (y -> y', z)
                let y1 = y * cx;
                let z1 = y * sx;
                // rotate around Y (x, z -> x', z')
                let x2 = x * cy + z1 * sy;
                let z2 = -x * sy + z1 * cy;
                // rotate around Z
                let x3 = x2 * cz - y1 * sz;
                let y3 = x2 * sz + y1 * cz;
                let f = PERSPECTIVE / (PERSPECTIVE - z2).max(80.0);
                // egui 0.37 wants NORMALIZED uvs (0..1), not texture pixels
                let mut u = fx;
                let mut v = fy;
                if self.flip_h {
                    u = 1.0 - u;
                }
                if self.flip_v {
                    v = 1.0 - v;
                }
                mesh.vertices.push(egui::epaint::Vertex {
                    pos: Pos2 { x: c.x + x3 * f, y: c.y + y3 * f },
                    uv: egui::pos2(u, v),
                    color: tint,
                });
            }
        }
        for gy in 0..N {
            for gx in 0..N {
                let a = (gy * (N + 1) + gx) as u32;
                let b = a + 1;
                let d = a + (N + 1) as u32;
                let e = d + 1;
                mesh.indices.extend_from_slice(&[a, b, d, b, e, d]);
            }
        }
        ui.painter().add(mesh);
    }
}

fn glyph_button(ui: &mut egui::Ui, g: char, hint: &str) -> egui::Response {
    let resp = ui.add(
        egui::Button::new(egui::RichText::new(String::from(g)).size(16.0))
            .min_size(Vec2::new(30.0, 30.0)),
    );
    resp.on_hover_text(hint)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = parse_args();
    // bare launch (e.g. auto-start at logon): reopen the last pinned picture
    if args.file.is_none() {
        if let Some(last) = cfg_last() {
            args.file = Some(std::path::PathBuf::from(last));
        }
    }
    // "Remove image" cleared the selection: an auto-start launch (the Run key
    // passes --startup) with nothing selected does not open a window at all.
    if args.startup && args.file.is_none() {
        return Ok(());
    }
    // upgrade a Run value left by an older build so it carries --startup
    if !args.startup && autostart_get() {
        let _ = autostart_set(true);
    }
    let geom = args
        .file
        .as_ref()
        .and_then(|f| cfg_geom(&f.to_string_lossy().to_string()));
    let title = args
        .file
        .as_ref()
        .and_then(|f| f.file_name().map(|n| format!("PinPicture — {}", n.to_string_lossy())))
        .unwrap_or_else(|| "PinPicture".to_owned());

    let mut vb = egui::ViewportBuilder::default()
        .with_inner_size([geom.map_or(640.0, |g| g.w), geom.map_or(480.0, |g| g.h)])
        .with_transparent(true)
        .with_decorations(false)
        // NOTE: deliberately NOT with_visible(false): deferred showing (the
        // old no-flash trick) could leave the GL surface unpresented until an
        // unrelated window event kicked it (the "blank until I toggle
        // click-through" bug). A standard visible start always paints; the
        // per-frame style hook strips the taskbar button within the first
        // frames, so at most a sub-100ms flash remains.
        .with_visible(true)
        // winit's own passthrough is deliberately NOT used: applying it pairs
        // WS_EX_LAYERED with WS_EX_TRANSPARENT and that combination can blank
        // the GL surface at startup. The style hook's WM_NCHITTEST subclass
        // implements click-through instead (see win_taskbar).
        .with_mouse_passthrough(false)
        .with_window_level(if geom.map(|g| g.topmost).unwrap_or(true) {
            egui::WindowLevel::AlwaysOnTop
        } else {
            egui::WindowLevel::Normal
        })
        .with_title(title);
    if let (Some(x), Some(y)) = (args.x, args.y) {
        vb = vb.with_position(Pos2 { x, y });
    } else if let Some(g) = geom {
        vb = vb.with_position(Pos2 { x: g.x, y: g.y });
    }

    let opts = eframe::NativeOptions {
        viewport: vb,
        ..Default::default()
    };
    eframe::run_native(
        "PinPicture",
        opts,
        Box::new(move |cc| Ok(Box::new(PinApp::new(cc, args, geom)))),
    )
    .map_err(|e| format!("eframe error: {e}"))?;
    Ok(())
}
