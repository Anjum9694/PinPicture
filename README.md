# PinPicture

A Windows desktop utility that pins any picture on top of everything — floating, topmost, click-through, animated and transparent pictures supported.

Use it as a reference while designing, painting or drawing, or as a click-through overlay (e.g. for modelling 3D assets).

![snap01](https://raw.githubusercontent.com/vhanla/PinPicture/main/gitassets/snap01.png)

> **Rust port.** PinPicture is now a single small native executable (eframe/egui) with no runtime
> dependencies — download it from the [Releases page](https://github.com/Anjum9694/PinPicture/releases)
> or [build it yourself](#build). The original Delphi / FireMonkey version lives upstream at
> [vhanla/PinPicture](https://github.com/vhanla/PinPicture).
>
> Each pin is its own light process and has **no taskbar button** — pins sit on the desktop like
> desktop items, and every pin is managed through its tray icon.

## Picture formats

| | Supported | | Planned |
|---|---|---|---|
| [x] BMP | [x] GIF (animated) | [ ] SVG | [ ] FLIF |
| [x] JPEG | [x] PNG | | |
| [x] TIFF | [x] WEBP | | |

## Features

- [x] Pin (a.k.a. TopMost)
- [x] Click-through — click and drag what's underneath the picture
- [x] Alpha transparency adjuster
- [x] Zoom (content stays crisp; zoom in to inspect, zoom out to fit)
- [x] Resize from any edge or corner, move by dragging the picture, and **Lock Position** to hold a pin in place
- [x] Rotate, including 3D rotation (X / Y / Z) with horizontal & vertical flips
- [x] Annotate: pen & highlighter drawn right on the pin — adjustable thickness and colour, undo / clear
- [x] Multiple pictures at once — multi-select in the Open dialog; each extra picture opens its own pin window
- [x] Remembers every pin: position, size, topmost, click-through and lock survive reboots (`PinPicture.cfg` beside the exe), and a bare launch reopens your last pin
- [x] Auto start on Windows logon
- [x] System-tray icon per pin
- [ ] Color picker (for itself only)
- [ ] Slideshow
- [ ] Tabbed (selectable pictures)
- [ ] Follow mouse
- [ ] Keep picture on all virtual desktops
- [ ] Attach to window (visible only when you are working on a specific window)

Annotations never touch the image file on disk: strokes are stored in a small file beside the
executable (one per picture) and ride the picture's zoom, pan and rotation.

## Usage

- **Right-click the picture** for the full menu: Open, Zoom, Rotate (X/Y/Z + flips), Alpha, Annotate, Topmost, Click-through, Button bar, Lock Position, Auto Start, Remove image, About, Close.
- The button bar hides itself once a picture is loaded; **double-click the picture** to bring it back. With no picture loaded, the bar is shown — Open from there too.
- **Zoom:** Ctrl + mouse wheel (or pinch).
- **Move:** drag the picture anywhere. **Resize:** grab any edge or corner — the grips are invisible, but the cursor changes there.
- **Annotate:** pick *Pen* or *Highlighter* in the Annotate submenu and drag on the picture; widths, colours, Undo and Clear live in the same menu.
- **Remove image** unpins the picture without touching the file — the window returns to its empty state so you can open another.
- **Tray icon:** double-click brings the pin back on top; right-click gives *Hide / Show picture*, *Toggle Topmost*, *Toggle Click-through* and *Exit*.
- **Command line / Open with:**

  ```
  PinPicture.exe --file C:\path\picture.png --x 100 --y 100
  ```

Using it as a click-through overlay guide for 3D modelling:

![snap02](https://raw.githubusercontent.com/vhanla/PinPicture/main/gitassets/snap02.png)

## Build

```
cargo build --release
```

Produces `target\release\PinPicture.exe` (Windows x64, ~8 MB, statically linked — no installers, no
runtime). Everything stays portable: settings live in `PinPicture.cfg` beside the exe, and each
picture's annotations in an `anno_*.strokes` file beside it as well. *Auto start* registers the exe
in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.

## Legacy notes (original Delphi/FireMonkey version)

- Effects (hue, brightness, blur, …) existed but were disabled — they consumed a lot of memory.
- After rotating in 3D mode, the effect trackbars could lose their original coordinates.

## Support

If you find this tool useful and want its development to continue, your support is appreciated.
