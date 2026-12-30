#![windows_subsystem = "windows"]
use eframe::egui;
use std::{env, fs, io::Write, os::windows::process::CommandExt, path::PathBuf, process::{Child, Command}, ptr::null_mut, sync::{Arc, Mutex}, thread, time::{Duration, Instant}};
use windows_sys::Win32::{Foundation::*, System::Power::*, UI::{Shell::*, WindowsAndMessaging::*}};

const PIPE: &str = r"\\.\pipe\livewall";
const NO_WINDOW: u32 = 0x0800_0000;
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain([0]).collect() }

unsafe extern "system" fn find_worker(top: HWND, out: LPARAM) -> BOOL {
    let view = wide("SHELLDLL_DefView");
    if !FindWindowExW(top, null_mut(), view.as_ptr(), null_mut()).is_null() {
        let w = FindWindowExW(null_mut(), top, wide("WorkerW").as_ptr(), null_mut());
        if !w.is_null() { *(out as *mut HWND) = w; }
    }
    1
}

/// Lấy cửa sổ nằm sau các icon desktop.
fn desktop_window() -> HWND {
    unsafe {
        let progman = FindWindowW(wide("Progman").as_ptr(), null_mut());
        SendMessageTimeoutW(progman, 0x052C, 0xD, 1, SMTO_NORMAL, 1000, null_mut());
        // Windows 11 24H2 trở lên: WorkerW là cửa sổ con của Progman, phải kiểm tra trước
        let mut worker = FindWindowExW(progman, null_mut(), wide("WorkerW").as_ptr(), null_mut());
        if worker.is_null() {
            // Windows 10 và Windows 11 cũ
            EnumWindows(Some(find_worker), &mut worker as *mut HWND as LPARAM);
        }
        if worker.is_null() { progman } else { worker }
    }
}

/// Đang chơi game / trình chiếu toàn màn hình, hoặc đang dùng pin.
fn should_pause(on_full: bool, on_battery: bool) -> bool {
    unsafe {
        let mut state = 0;
        let busy = SHQueryUserNotificationState(&mut state) == 0 && matches!(state, 2 | 3 | 4);
        let mut power: SYSTEM_POWER_STATUS = std::mem::zeroed();
        let battery = GetSystemPowerStatus(&mut power) != 0 && power.ACLineStatus == 0;
        (on_full && busy) || (on_battery && battery)
    }
}

fn reg(args: &[&str]) -> bool {
    Command::new("reg").args(args).creation_flags(NO_WINDOW).status().map(|s| s.success()).unwrap_or(false)
}

fn dir() -> PathBuf {
    let d = PathBuf::from(env::var("APPDATA").unwrap_or_default()).join("livewall");
    let _ = fs::create_dir_all(&d);
    d
}

struct Engine {
    files: Vec<String>, current: usize, player: Option<Child>, status: String,
    volume: u32, speed: f32, fit: u32, slide_min: u32, shuffle: bool,
    pause_full: bool, pause_battery: bool, user_pause: bool, paused: bool, since: Instant,
}

impl Engine {
    fn load() -> Self {
        let mut e = Engine { files: vec![], current: 0, player: None, status: "Chưa chọn hình".into(),
            volume: 0, speed: 1.0, fit: 0, slide_min: 0, shuffle: false,
            pause_full: true, pause_battery: true, user_pause: false, paused: false, since: Instant::now() };
        for line in fs::read_to_string(dir().join("config.txt")).unwrap_or_default().lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let n: u32 = v.parse().unwrap_or(0);
            match k {
                "file" => e.files.push(v.into()), "current" => e.current = n as usize,
                "volume" => e.volume = n, "speed" => e.speed = v.parse().unwrap_or(1.0),
                "fit" => e.fit = n, "slide" => e.slide_min = n, "shuffle" => e.shuffle = n == 1,
                "full" => e.pause_full = n == 1, "battery" => e.pause_battery = n == 1, _ => {}
            }
        }
        e
    }
    fn save(&self) {
        let mut t = format!("current={}\nvolume={}\nspeed={}\nfit={}\nslide={}\nshuffle={}\nfull={}\nbattery={}\n",
            self.current, self.volume, self.speed, self.fit, self.slide_min, self.shuffle as u8,
            self.pause_full as u8, self.pause_battery as u8);
        for f in &self.files { t += &format!("file={f}\n"); }
        let _ = fs::write(dir().join("config.txt"), t);
    }
    fn stop(&mut self) {
        if let Some(mut p) = self.player.take() {
            let _ = p.kill();
            let _ = p.wait();
            unsafe { SystemParametersInfoW(SPI_SETDESKWALLPAPER, 0, null_mut(), 0); }
        }
        self.status = "Đã tắt hình nền động".into();
    }
    fn send(&self, prop: &str, value: String) -> bool {
        if self.player.is_none() { return false; }
        let Ok(mut pipe) = fs::OpenOptions::new().read(true).write(true).open(PIPE) else { return false };
        pipe.write_all(format!("{{\"command\":[\"set_property\",\"{prop}\",{value}]}}\n").as_bytes()).is_ok()
    }
    fn apply_settings(&self) {
        self.send("volume", self.volume.to_string());
        self.send("speed", self.speed.to_string());
        self.send("panscan", if self.fit == 0 { "1.0" } else { "0.0" }.into());
        self.send("keepaspect", (self.fit != 2).to_string());
    }
    /// test = true: phát trong cửa sổ thường để kiểm tra mpv
    fn play(&mut self, i: usize, test: bool) {
        let Some(file) = self.files.get(i).cloned() else { return };
        self.stop();
        self.current = i;
        self.paused = false;
        self.since = Instant::now();
        let local = env::current_exe().unwrap_or_default().with_file_name("mpv.exe");
        let mut cmd = Command::new(if local.exists() { local } else { "mpv.exe".into() });
        cmd.args(["--no-config", "--loop-file=inf", "--image-display-duration=inf", "--hwdec=auto-safe",
                  "--profile=fast", "--cache=no", "--demuxer-max-bytes=8MiB", "--demuxer-max-back-bytes=0"])
            .arg(format!("--log-file={}", dir().join("mpv.log").display()))
            .arg(format!("--volume={}", self.volume))
            .arg(format!("--speed={}", self.speed))
            .arg(format!("--panscan={}", if self.fit == 0 { 1 } else { 0 }))
            .arg(format!("--keepaspect={}", if self.fit == 2 { "no" } else { "yes" }));
        if !test {
            cmd.arg(format!("--wid={}", desktop_window() as usize))
                .arg(format!("--input-ipc-server={PIPE}"))
                .args(["--no-osc", "--no-input-default-bindings"]);
        }
        match cmd.arg("--").arg(&file).creation_flags(NO_WINDOW).spawn() {
            Ok(c) => { self.player = Some(c); self.status = format!("Đang phát: {}", name(&file)); }
            Err(e) => self.status = format!("Không chạy được mpv.exe: {e}"),
        }
        self.save();
    }
    fn next(&mut self) {
        let n = self.files.len();
        if n == 0 { return; }
        let step = if self.shuffle && n > 1 {
            1 + std::time::UNIX_EPOCH.elapsed().map(|d| d.subsec_nanos() as usize).unwrap_or(0) / 100 % (n - 1)
        } else { 1 };
        self.play((self.current + step) % n, false);
    }
    fn tick(&mut self) {
        if let Some(Ok(Some(code))) = self.player.as_mut().map(|p| p.try_wait()) {
            self.player = None;
            self.status = format!("mpv đã dừng ({code}). Bấm \"Mở nhật ký\" để xem lỗi.");
        }
        if self.player.is_none() { return; }
        let want = self.user_pause || should_pause(self.pause_full, self.pause_battery);
        if want != self.paused && self.send("pause", want.to_string()) { self.paused = want; }
        if !want && self.slide_min > 0 && self.since.elapsed().as_secs() >= self.slide_min as u64 * 60 { self.next(); }
    }
}

fn name(path: &str) -> String {
    PathBuf::from(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.into())
}

struct Ui { engine: Arc<Mutex<Engine>>, search: String, autostart: bool }

impl eframe::App for Ui {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        let shared = self.engine.clone();
        let mut e = shared.lock().unwrap();
        let mut add: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());

        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui.button("➕ Thêm file").clicked() {
                    add.extend(rfd::FileDialog::new()
                        .add_filter("Ảnh và video", &["mp4", "mkv", "webm", "mov", "avi", "gif", "jpg", "jpeg", "png", "webp", "bmp"])
                        .add_filter("Tất cả", &["*"]).pick_files().unwrap_or_default());
                }
                if ui.button(if e.user_pause { "▶ Tiếp tục" } else { "⏸ Tạm dừng" }).clicked() { e.user_pause = !e.user_pause; }
                if ui.button("⏭ Hình kế").clicked() { e.next(); }
                if ui.button("⏹ Tắt").clicked() { e.stop(); }
                ui.text_edit_singleline(&mut self.search).on_hover_text("Tìm theo tên");
            });
        });
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.label(&e.status);
            ui.horizontal(|ui| {
                if ui.button("Thử trong cửa sổ").clicked() { let i = e.current; e.play(i, true); }
                if ui.button("Mở nhật ký").clicked() { let _ = Command::new("notepad").arg(dir().join("mpv.log")).spawn(); }
            });
        });
        egui::SidePanel::right("settings").min_width(290.0).show(ctx, |ui| {
            ui.heading("Cài đặt");
            let mut changed = ui.add(egui::Slider::new(&mut e.volume, 0..=100).text("Âm lượng")).changed();
            changed |= ui.add(egui::Slider::new(&mut e.speed, 0.25..=2.0).text("Tốc độ")).changed();
            ui.label("Cách hiển thị");
            for (v, t) in [(0, "Lấp đầy"), (1, "Vừa khung"), (2, "Kéo giãn")] {
                changed |= ui.radio_value(&mut e.fit, v, t).changed();
            }
            ui.separator();
            let mut other = ui.add(egui::Slider::new(&mut e.slide_min, 0..=120).text("Đổi hình (phút)"))
                .on_hover_text("0 = không tự đổi").changed();
            other |= ui.checkbox(&mut e.shuffle, "Đổi ngẫu nhiên").changed();
            other |= ui.checkbox(&mut e.pause_full, "Dừng khi toàn màn hình").changed();
            other |= ui.checkbox(&mut e.pause_battery, "Dừng khi dùng pin").changed();
            if ui.checkbox(&mut self.autostart, "Khởi động cùng Windows").changed() {
                if self.autostart {
                    let exe = format!("\"{}\" --bg", env::current_exe().unwrap_or_default().display());
                    self.autostart = reg(&["add", RUN_KEY, "/v", "livewall", "/d", &exe, "/f"]);
                } else {
                    reg(&["delete", RUN_KEY, "/v", "livewall", "/f"]);
                }
            }
            if changed { e.apply_settings(); }
            if changed || other { e.save(); }
            ui.separator();
            ui.small("Đóng cửa sổ: hình nền vẫn chạy ngầm.\nMuốn tắt hẳn: bấm Tắt rồi đóng.");
        });
        egui::CentralPanel::default().show(ctx, |ui| {
            if e.files.is_empty() { ui.label("Kéo thả ảnh hoặc video vào đây, hoặc bấm Thêm file."); }
            let (mut play, mut remove) = (None, None);
            let q = self.search.to_lowercase();
            egui::ScrollArea::vertical().show(ui, |ui| {
                for (i, f) in e.files.iter().enumerate().filter(|(_, f)| name(f).to_lowercase().contains(&q)) {
                    ui.horizontal(|ui| {
                        if ui.button("🗑").on_hover_text("Bỏ khỏi danh sách").clicked() { remove = Some(i); }
                        if ui.selectable_label(i == e.current, name(f)).on_hover_text(f).clicked() { play = Some(i); }
                    });
                }
            });
            if let Some(i) = play { e.play(i, false); }
            if let Some(i) = remove {
                if i == e.current { e.stop(); }
                e.files.remove(i);
                if i < e.current { e.current -= 1; }
                e.save();
            }
        });
        if !add.is_empty() {
            let first = e.files.len();
            e.files.extend(add.iter().map(|p| p.display().to_string()));
            e.play(first, false);
        }
        ctx.request_repaint_after(Duration::from_secs(1));
    }
    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        let mut e = self.engine.lock().unwrap();
        e.save();
        let running = e.player.is_some();
        e.stop();
        // Đang phát thì chuyển sang chạy ngầm, không còn cửa sổ
        if running {
            if let Ok(exe) = env::current_exe() { let _ = Command::new(exe).arg("--bg").spawn(); }
        }
    }
}

fn main() -> eframe::Result {
    // Tắt bản LiveWall khác (kèm mpv của nó) để không phát chồng nhau
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/IM", "livewall.exe", "/FI", &format!("PID ne {}", std::process::id())])
        .creation_flags(NO_WINDOW).status();
    let mut engine = Engine::load();
    let i = engine.current;
    engine.play(i, false);
    if env::args().any(|a| a == "--bg") {
        loop {
            thread::sleep(Duration::from_secs(1));
            engine.tick();
        }
    }
    let engine = Arc::new(Mutex::new(engine));
    let worker = engine.clone();
    thread::spawn(move || loop {
        thread::sleep(Duration::from_secs(1));
        worker.lock().unwrap().tick();
    });
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([760.0, 500.0]),
        ..Default::default()
    };
    eframe::run_native("LiveWall", options, Box::new(|cc| {
        // Font hệ thống để hiện đủ dấu tiếng Việt
        if let Ok(bytes) = fs::read(r"C:\Windows\Fonts\segoeui.ttf") {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert("segoe".into(), egui::FontData::from_owned(bytes));
            fonts.families.get_mut(&egui::FontFamily::Proportional).unwrap().insert(0, "segoe".into());
            cc.egui_ctx.set_fonts(fonts);
        }
        let autostart = reg(&["query", RUN_KEY, "/v", "livewall"]);
        Ok(Box::new(Ui { engine, search: String::new(), autostart }))
    }))
}
