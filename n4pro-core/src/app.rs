// 应用核心：配置装载、页面渲染、HID 收发、输入事件、动作执行

use crate::actions::{self, Effect, Trigger};
use crate::config::{self, ActionDef, Scene};
use crate::debounce::{Debouncer, Source};
use crate::device::{input::InputEvent, protocol, HidDevice};
use crate::render::key::{render_key, render_label};
use crate::render::knob::render_knob;
use crate::render::touchbar::{render_black_bar, render_control_bar, BTN_STEP};
use crate::render::ImageCache;
use std::collections::{BTreeMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 轻点兜底判定：触点最大位移（像素），超过视为滑动
const TAP_MAX_MOVE: i32 = 12;
/// 轻点兜底判定：最长按住时长，超过视为长按不触发
const TAP_MAX_HOLD: Duration = Duration::from_millis(600);

/// 写线程消息：整页刷新批次可被更新的一批整体替换，避免队列积压
enum WriteMsg {
    /// 普通帧（心跳、触摸条局部刷新等）
    Frames(Vec<Vec<u8>>),
    /// 整页刷新批次（以 CLE 开头）
    Refresh(Vec<Vec<u8>>),
}

/// 动作线程回传的效果：带页面代次，代次不一致说明用户已切页，结果丢弃
pub struct EffectMsg {
    pub generation: u64,
    pub effect: Effect,
}

/// 会话结束方式：退出程序 / 等待设备后重连
enum SessionEnd {
    Exit,
    Reconnect,
}

/// 退出信号句柄：供控制台 Ctrl+C/关窗回调直接写结束帧
static EXIT_DEV: Mutex<Option<Arc<HidDevice>>> = Mutex::new(None);

/// 会话运行标记：心跳线程据此退出
static SESSION_RUNNING: AtomicBool = AtomicBool::new(false);

/// 退出标记：置位后写线程停止发送图像帧，保证结束帧是最后一帧
static EXITING: AtomicBool = AtomicBool::new(false);

/// 托盘/控制台退出请求：主循环检测到后结束会话并优雅返回（替代直接 process::exit）
static EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);

/// 控制台退出回调：先停写线程，再直接同步写 CLE+DC 帧，避免传输中途断开
pub fn send_exit_frame_from_handler() {
    let dev = EXIT_DEV.lock().ok().and_then(|guard| guard.clone());
    if let Some(dev) = dev {
        EXITING.store(true, Ordering::Relaxed);
        // write_frame 内部持有 write_lock，保证单帧不交错
        match dev.write_frame(&protocol::exit_frames()) {
            Ok(()) => crate::log_info!("已发送退出信号（CLE+DC）"),
            Err(e) => crate::log_warn!("退出信号发送失败：{}", e),
        }
        // 必须保留：write_lock 只保证帧不交错，不保证固件已处理完 CLE+DC。
        // 缺少此等待时进程会立即退出，设备端收不到结束信号，导致设备不断开
        std::thread::sleep(Duration::from_millis(120));
    }
}

/// 托盘/系统退出入口：发送结束帧并请求主循环优雅退出（统一走 end_session 收尾）
pub fn graceful_exit() {
    send_exit_frame_from_handler();
    EXIT_REQUESTED.store(true, Ordering::SeqCst);
}

/// 逐帧写入设备，并对图像头/结束帧做少量节流
fn write_frames(dev: &HidDevice, frames: &[Vec<u8>]) {
    for frame in frames {
        if EXITING.load(Ordering::Relaxed) {
            return;
        }
        if let Err(e) = dev.write_frame(frame) {
            crate::log_error!("{}", e);
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        let tag = if frame.len() >= 9 {
            &frame[6..9]
        } else {
            &frame[..0]
        };
        if tag == b"BAT" {
            std::thread::sleep(Duration::from_millis(10));
        } else if tag == b"STP" || tag == b"CONNECT" {
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

/// 运行选项：把命令行开关收敛为一个结构体，避免长参数列表
#[derive(Default, Clone, Copy)]
pub struct Options {
    pub dry_run: bool,
    pub dump_frames: bool,
    pub no_device: bool,
    pub once: bool,
    pub probe: bool,
    pub log_input: bool,
    pub slot_test: bool,
    pub no_bgpic: bool,
}

pub struct App {
    cfg: config::AppConfig,
    scene: Scene,
    /// 当前设备可用的场景列表（已按设备过滤并排序）
    scene_list: Vec<PathBuf>,
    page_dir: PathBuf,
    page_idx: usize,
    actions: BTreeMap<String, ActionDef>,
    cache: ImageCache,
    knob_mode: bool,
    scroll: i32,
    scroll_start: i32,
    no_bgpic: bool,
    /// 设备是否处于息屏状态
    sleeping: bool,
    tx: Option<SyncSender<WriteMsg>>,
    dump: Option<std::fs::File>,
    dry_run: bool,
    key_down: [bool; 11],
    touch_active: bool,
    touch_start: Option<(i32, i32)>,
    touch_last: (i32, i32),
    /// 本次触摸的按下坐标与时刻（无 ARX 坐标帧时仍可用于轻点兜底）
    touch_down: Option<(i32, Instant)>,
    /// 本次触摸是否已收到固件 BarTap 点击帧（收到则不再走本地轻点兜底）
    bar_tap_seen: bool,
    last_bar_render: Instant,
    no_device: bool,
    once: bool,
    probe: bool,
    log_input: bool,
    slot_test: bool,
    /// 动作线程池（长动作不阻塞输入与切页）
    pool: crate::pool::ActionPool,
    /// 动作线程回传效果
    effect_tx: Sender<EffectMsg>,
    effect_rx: Receiver<EffectMsg>,
    /// 正在执行的动作 ID 集合：同一动作执行期间重复触发被忽略
    running: Arc<Mutex<HashSet<String>>>,
    /// 页面代次：切页/切场景时递增，用于丢弃迟到的动作效果
    page_generation: u64,
    /// 点击防抖：图像槽位按键与 Control Bar 点击在窗口内只响应一次
    debouncer: Debouncer,
    /// 读线程句柄：会话结束时等待其退出，确保设备句柄释放后再重连
    reader: Option<std::thread::JoinHandle<()>>,
}

impl App {
    pub fn new(cfg: config::AppConfig, opts: Options) -> Result<Self, String> {
        let scene = config::load_scene(&cfg.profile_dir)?;
        let knob_mode = cfg.knob_mode;
        let dump = if opts.dump_frames {
            let path = crate::platform::win::exe_dir().join("frames_dump.txt");
            crate::log_info!("帧转储文件：{}", path.display());
            OpenOptions::new().create(true).append(true).open(path).ok()
        } else {
            None
        };
        let (effect_tx, effect_rx) = channel();
        let mut app = App {
            cfg,
            scene,
            scene_list: Vec::new(),
            page_dir: PathBuf::new(),
            page_idx: 0,
            actions: BTreeMap::new(),
            cache: ImageCache::default(),
            knob_mode,
            scroll: 0,
            scroll_start: 0,
            no_bgpic: opts.no_bgpic,
            sleeping: false,
            tx: None,
            dump,
            dry_run: opts.dry_run,
            key_down: [false; 11],
            touch_active: false,
            touch_start: None,
            touch_last: (0, 0),
            touch_down: None,
            bar_tap_seen: false,
            last_bar_render: Instant::now(),
            no_device: opts.no_device,
            once: opts.once,
            probe: opts.probe,
            log_input: opts.log_input,
            slot_test: opts.slot_test,
            pool: crate::pool::ActionPool::new(15, 3),
            effect_tx,
            effect_rx,
            running: Arc::new(Mutex::new(HashSet::new())),
            page_generation: 0,
            debouncer: Debouncer::new(),
            reader: None,
        };
        app.resolve_current_page();
        app.load_current_page();
        // 官方 Scene Shift 只轮换当前设备的场景（manifest DeviceUUID/序列号匹配）
        app.scene_list = build_scene_list(&app.cfg, &app.scene);
        crate::log_info!("可用场景：{} 个（按设备过滤）", app.scene_list.len());
        // 官方把触摸条滚动位置存在 Settings.widgetCurrX（负值），启动时恢复
        let max = app.max_scroll();
        app.scroll = (-app.scene.touchbar_curr_x).clamp(0, max);
        Ok(app)
    }

    /// 根据 Pages.Current 定位当前页索引
    fn resolve_current_page(&mut self) {
        let current = self.scene.current_page.clone().unwrap_or_default();
        if let Some(pos) = self.scene.pages.iter().position(|p| *p == current) {
            self.page_idx = pos;
        } else {
            self.page_idx = 0;
        }
        crate::log_info!(
            "场景：{}，页面 {}/{}，当前页：{}",
            self.scene.name,
            self.page_idx + 1,
            self.scene.pages.len().max(1),
            current
        );
    }

    /// 加载当前页的动作与图片基准目录
    fn load_current_page(&mut self) {
        // 页面内容变化即递增代次：迟到的动作效果与服务中的旧渲染结果都会被丢弃
        self.page_generation += 1;
        // 页面已变，只清空 Control Bar 防抖记录；按键记录保留，
        // 否则设备重复上报的按下帧会失去抑制，导致同一次按键触发两次动作
        self.debouncer.clear_bar();
        self.actions.clear();
        self.cache.clear();
        let page_name = self
            .scene
            .pages
            .get(self.page_idx)
            .cloned()
            .unwrap_or_default();
        let scene_name = self
            .scene
            .dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        if page_name == scene_name || page_name.is_empty() {
            self.page_dir = self.scene.dir.clone();
            self.actions = self.scene.root_actions.clone();
        } else {
            let dir = self.scene.dir.join("profiles").join(&page_name);
            match config::load_page_actions(&dir) {
                Ok(map) => {
                    self.page_dir = dir;
                    self.actions = map;
                }
                Err(e) => {
                    crate::log_error!("加载页面失败：{}", e);
                    self.page_dir = self.scene.dir.clone();
                    self.actions = self.scene.root_actions.clone();
                }
            }
        }
        crate::log_info!(
            "当前页目录：{}，动作数：{}",
            self.page_dir.display(),
            self.actions.len()
        );
    }

    pub fn run(&mut self) {
        // 外层循环：设备断开后关闭句柄、等待 USB 接入、重新初始化
        loop {
            match self.run_session() {
                SessionEnd::Exit => return,
                SessionEnd::Reconnect => {
                    crate::log_warn!("设备通信中断，进入 USB 等待模式");
                    crate::platform::device_watch::wait_for_device(&EXIT_REQUESTED);
                    if EXIT_REQUESTED.load(Ordering::SeqCst) {
                        crate::log_info!("等待期间收到退出请求");
                        return;
                    }
                }
            }
        }
    }

    /// 单次设备会话；返回 Exit（不再重连）或 Reconnect（等待设备）
    fn run_session(&mut self) -> SessionEnd {
        if self.no_device {
            crate::log_warn!("--no-device：跳过设备打开（离线验证）");
            return self.run_offline();
        }

        let dev = match HidDevice::open_n4pro() {
            Ok(d) => {
                crate::log_info!(
                    "已打开 N4 Pro：输出 {}B / 输入 {}B",
                    d.output_len,
                    d.input_len
                );
                Arc::new(d)
            }
            Err(e) => {
                crate::log_warn!("设备打开失败：{}", e);
                return SessionEnd::Reconnect;
            }
        };

        let input_len = dev.input_len.max(513);
        // 新会话复位按键边沿状态：断连时若某个键正处于按下状态，
        // 残留标记会让重连后的首次按下被误判为重复帧而丢失
        self.key_down = [false; 11];
        // 有界写队列：设备卡顿/断连时不再无界积压，满则丢弃新帧（由写线程快速消费）
        let (write_tx, write_rx) = sync_channel::<WriteMsg>(8);
        let (read_tx, read_rx) = channel::<Vec<u8>>();
        self.tx = Some(write_tx.clone());
        if let Ok(mut guard) = EXIT_DEV.lock() {
            *guard = Some(Arc::clone(&dev));
        }
        SESSION_RUNNING.store(true, Ordering::SeqCst);
        // 新会话复位退出标记，避免复用退出回调后写线程永久停发
        EXITING.store(false, Ordering::SeqCst);

        let dev_writer = Arc::clone(&dev);
        std::thread::spawn(move || {
            while let Ok(msg) = write_rx.recv() {
                match msg {
                    // 整页刷新：丢弃排队中的旧批次/旧帧，只发送最新一批，避免积压
                    WriteMsg::Refresh(frames) => {
                        let mut latest = frames;
                        let mut tail: Vec<WriteMsg> = Vec::new();
                        while let Ok(next) = write_rx.try_recv() {
                            match next {
                                WriteMsg::Refresh(f) => {
                                    latest = f;
                                    tail.clear();
                                }
                                other => tail.push(other),
                            }
                        }
                        write_frames(&dev_writer, &latest);
                        // 保留刷新批次之后的消息（如启动握手 CONNECT）
                        for msg in tail {
                            if let WriteMsg::Frames(f) = msg {
                                write_frames(&dev_writer, &f);
                            }
                        }
                    }
                    WriteMsg::Frames(frames) => write_frames(&dev_writer, &frames),
                }
            }
        });

        let dev_reader = Arc::clone(&dev);
        let reader_handle = std::thread::spawn(move || {
            let mut buf = vec![0u8; input_len];
            loop {
                if !SESSION_RUNNING.load(Ordering::SeqCst) {
                    break;
                }
                match dev_reader.read_report(&mut buf, &SESSION_RUNNING) {
                    Ok(Some(n)) if n > 0 => {
                        if read_tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Ok(Some(_)) => {}
                    // 会话结束：读已取消，线程退出并释放设备句柄
                    Ok(None) => break,
                    Err(e) => {
                        crate::log_error!("读取失败：{}", e);
                        // 空帧作为断开标记，通知主循环结束本次会话
                        let _ = read_tx.send(Vec::new());
                        break;
                    }
                }
            }
        });

        self.reader = Some(reader_handle);

        // 等待设备就绪后再发命令
        std::thread::sleep(Duration::from_millis(300));

        if self.probe {
            crate::log_info!("--probe：仅发送 DIS + LIG 后退出");
            self.emit(vec![protocol::dis(), protocol::lig(self.cfg.brightness)]);
            std::thread::sleep(Duration::from_millis(600));
            send_exit_frame_from_handler();
            self.end_session();
            return SessionEnd::Exit;
        }

        // 初始化命令（与已验证可行的最小序列一致）
        self.emit(vec![protocol::dis(), protocol::lig(self.cfg.brightness)]);

        // 2 秒心跳，避免固件超时断链；会话结束后自动退出
        if let Some(tx) = self.tx.clone() {
            std::thread::spawn(move || loop {
                std::thread::sleep(Duration::from_secs(2));
                if !SESSION_RUNNING.load(Ordering::SeqCst) {
                    break;
                }
                match tx.try_send(WriteMsg::Frames(vec![protocol::rgbs()])) {
                    Ok(()) => {}
                    Err(TrySendError::Disconnected(_)) => break,
                    // 队列满时丢弃本次心跳，下个周期重试
                    Err(TrySendError::Full(_)) => {}
                }
            });
        }

        if self.slot_test {
            let mut frames = vec![protocol::cle()];
            for slot in 1u8..=15 {
                match render_label(&slot.to_string(), 112, 112, 48) {
                    Ok(png) => frames.extend(protocol::bat_frames(&png, slot)),
                    Err(e) => crate::log_error!("槽位 {} 标定图失败：{}", slot, e),
                }
            }
            frames.push(protocol::setlb());
            frames.push(protocol::stp());
            crate::log_info!("槽位标定模式：已发送 1~15 编号图");
            self.emit(frames);
        } else {
            self.refresh_all();
        }
        self.emit(vec![protocol::connect()]);

        if self.once {
            // 单次模式下短暂等待设备回执，便于确认命令被接收
            let deadline = Instant::now() + Duration::from_millis(1500);
            while Instant::now() < deadline {
                match read_rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(buf) if !buf.is_empty() => self.handle_report(&buf),
                    Ok(_) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            crate::log_info!("--once：完成一次整页刷新后退出");
            send_exit_frame_from_handler();
            self.end_session();
            return SessionEnd::Exit;
        }

        // 主事件循环：20ms 短超时，其间处理动作线程回传的效果（长动作不再阻塞输入）
        loop {
            if EXIT_REQUESTED.load(Ordering::SeqCst) {
                crate::log_info!("收到退出请求，结束会话");
                self.end_session();
                return SessionEnd::Exit;
            }
            self.drain_effects();
            match read_rx.recv_timeout(Duration::from_millis(20)) {
                Ok(buf) if buf.is_empty() => {
                    crate::log_warn!("HID 读取线程检测到设备断开");
                    break;
                }
                Ok(buf) => self.handle_report(&buf),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    crate::log_warn!("HID 读线程已退出");
                    break;
                }
            }
        }
        self.end_session();
        SessionEnd::Reconnect
    }

    /// 离线模式（--no-device）：仅渲染与日志
    fn run_offline(&mut self) -> SessionEnd {
        if self.slot_test {
            let mut frames = vec![protocol::cle()];
            for slot in 1u8..=15 {
                if let Ok(png) = render_label(&slot.to_string(), 112, 112, 48) {
                    frames.extend(protocol::bat_frames(&png, slot));
                }
            }
            frames.push(protocol::setlb());
            frames.push(protocol::stp());
            self.emit(frames);
        } else {
            self.refresh_all();
        }
        if self.once {
            crate::log_info!("--once：完成一次整页刷新后退出");
            return SessionEnd::Exit;
        }
        loop {
            if EXIT_REQUESTED.load(Ordering::SeqCst) {
                crate::log_info!("离线模式收到退出请求");
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        SessionEnd::Exit
    }

    /// 结束会话：停止写线程、释放设备句柄
    fn end_session(&mut self) {
        SESSION_RUNNING.store(false, Ordering::SeqCst);
        self.tx = None;
        if let Ok(mut guard) = EXIT_DEV.lock() {
            *guard = None;
        }
        // 等待读线程退出：它持有 Arc<HidDevice>，退出后句柄才真正关闭。
        // 不等待会导致重连时旧句柄未释放，新会话打开设备失败
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
        // 等待写线程处理完当前帧并退出
        std::thread::sleep(Duration::from_millis(200));
    }

    /// 发送普通帧（含转储）
    fn emit(&mut self, frames: Vec<Vec<u8>>) {
        self.emit_msg(WriteMsg::Frames(frames));
    }

    /// 发送整页刷新批次（写线程会合并掉过期的旧批次）
    fn emit_refresh(&mut self, frames: Vec<Vec<u8>>) {
        self.emit_msg(WriteMsg::Refresh(frames));
    }

    fn emit_msg(&mut self, msg: WriteMsg) {
        let count = match &msg {
            WriteMsg::Frames(f) | WriteMsg::Refresh(f) => f.len(),
        };
        if let Some(file) = self.dump.as_mut() {
            let frames = match &msg {
                WriteMsg::Frames(f) | WriteMsg::Refresh(f) => f,
            };
            for frame in frames {
                let hex: String = frame.iter().map(|b| format!("{:02x}", b)).collect();
                let _ = writeln!(file, "{}", hex);
            }
            let _ = file.flush();
        }
        if let Some(tx) = &self.tx {
            // 有界队列：满时丢弃（主线程不阻塞），避免设备卡顿时帧无限积压
            if let Err(e) = tx.try_send(msg) {
                match e {
                    TrySendError::Full(_) => {
                        crate::log_warn!("写队列已满，丢弃 {} 帧（设备响应慢或传输中断）", count)
                    }
                    TrySendError::Disconnected(_) => {
                        crate::log_warn!("写线程已退出，丢弃 {} 帧", count)
                    }
                }
            }
        } else if self.no_device {
            crate::log_warn!("离线模式（--no-device）：{} 帧未发送", count);
        }
    }

    /// 触摸条帧（Control Bar=BGPIC / 旋钮模式=黑条+1~4 区）
    fn touchbar_frames(&mut self) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        if self.knob_mode {
            if !self.no_bgpic {
                if let Ok(black) = render_black_bar() {
                    frames.extend(protocol::bgpic_frames(&black, 800, 130));
                }
            }
            for slot in 1u8..=4 {
                match self.knob_png(slot) {
                    Ok(png) => frames.extend(protocol::bat_frames(&png, slot)),
                    Err(e) => crate::log_error!("触摸条区域 {} 渲染失败：{}", slot, e),
                }
            }
        } else if !self.no_bgpic {
            match self.bar_png() {
                Ok(png) => frames.extend(protocol::bgpic_frames(&png, 800, 130)),
                Err(e) => crate::log_error!("Control Bar 渲染失败：{}", e),
            }
        }
        frames
    }

    /// 只刷新触摸条（模式切换 / 滑动时使用，不动按键）
    fn refresh_touchbar(&mut self) {
        let mut frames = self.touchbar_frames();
        frames.push(protocol::setlb());
        frames.push(protocol::stp());
        crate::log_info!("触摸条刷新，共 {} 帧", frames.len());
        self.emit(frames);
    }

    /// 整页刷新：CLE → 触摸条 → 10 键 BAT → SETLB → STP（仅切页/启动时调用）
    fn refresh_all(&mut self) {
        let mut frames = vec![protocol::cle()];
        frames.extend(self.touchbar_frames());

        // 10 个物理按键（映射保持 slot = key + 5，不再改动）
        for key in 1u8..=10 {
            let slot = key_slot(key);
            let pos = key_pos(key);
            match self.key_png(&pos, key) {
                Ok(png) => frames.extend(protocol::bat_frames(&png, slot)),
                Err(e) => crate::log_error!("按键 {} 渲染失败：{}", key, e),
            }
        }
        frames.push(protocol::setlb());
        frames.push(protocol::stp());
        crate::log_info!(
            "整页刷新完成，共 {} 帧（{}）",
            frames.len(),
            if self.knob_mode {
                "旋钮模式"
            } else {
                "Control Bar"
            }
        );
        self.emit_refresh(frames);
    }

    /// Control Bar 最大滚动偏移：保证最后一个按钮能完整显示
    fn max_scroll(&self) -> i32 {
        let n = self.scene.touchbar.len() as i32;
        if n <= 0 {
            return 0;
        }
        let content_right = 25 + (n - 1) * BTN_STEP + 142;
        (content_right - 780).max(0)
    }

    /// Control Bar 整条图像（800×130）
    fn bar_png(&mut self) -> Result<Vec<u8>, String> {
        let sig = format!(
            "bar|{}|{}|{}",
            self.scene.dir.display(),
            self.scroll,
            self.page_idx
        );
        if let Some(v) = self.cache.get(&sig) {
            return Ok(v);
        }
        let png = render_control_bar(&self.scene.touchbar, &self.scene.dir, self.scroll)?;
        Ok(self.cache.put(sig, png))
    }

    /// 旋钮图像（176×112），页码用于翻页动作的内置图
    fn knob_png(&mut self, id: u8) -> Result<Vec<u8>, String> {
        let pos = format!("{},0", id.saturating_sub(1));
        let page_number = (self.page_idx + 1).min(10) as u8;
        // 官方以配置中的 State 作为当前显示状态
        let state_idx = self.actions.get(&pos).map(|a| a.state_index).unwrap_or(0);
        let sig = format!(
            "{}|knob|{}|{}|{}",
            self.page_dir.display(),
            pos,
            page_number,
            state_idx
        );
        if let Some(v) = self.cache.get(&sig) {
            return Ok(v);
        }
        let action = self.actions.get(&pos).cloned();
        let png = render_knob(action.as_ref(), &self.page_dir, state_idx, page_number)?;
        Ok(self.cache.put(sig, png))
    }

    fn key_png(&mut self, pos: &str, key: u8) -> Result<Vec<u8>, String> {
        // 官方以配置中的 State 作为当前显示状态；按下时预览下一状态（多状态键）
        let action = self.actions.get(pos).cloned();
        let (base, len) = action
            .as_ref()
            .map(|a| (a.state_index, a.states.len()))
            .unwrap_or((0, 0));
        let state_idx = if key > 0 && self.key_down[key as usize] && len > 1 {
            (base + 1).min(len - 1)
        } else {
            base.min(len.saturating_sub(1))
        };
        let sig = format!("{}|{}|{}", self.page_dir.display(), pos, state_idx);
        if let Some(v) = self.cache.get(&sig) {
            return Ok(v);
        }
        let png = render_key(action.as_ref(), &self.page_dir, state_idx)?;
        Ok(self.cache.put(sig, png))
    }

    /// 单键刷新：BAT 后立即 STP（官方单键更新时序）
    fn refresh_key(&mut self, key: u8) {
        let slot = key_slot(key);
        let pos = key_pos(key);
        match self.key_png(&pos, key) {
            Ok(png) => {
                let mut frames = protocol::bat_frames(&png, slot);
                frames.push(protocol::stp());
                self.emit(frames);
            }
            Err(e) => crate::log_error!("按键 {} 刷新失败：{}", key, e),
        }
    }

    /// 处理一帧输入报告
    fn handle_report(&mut self, buf: &[u8]) {
        if self.log_input {
            let head: String = buf.iter().take(24).map(|b| format!("{:02x}", b)).collect();
            crate::log_info!("输入 {} 字节：{}", buf.len(), head);
        }
        let Some(event) = crate::device::input::parse(buf) else {
            return;
        };
        match event {
            InputEvent::Key { index, down } => self.on_key(index, down),
            InputEvent::DialRotate { id, dir } => self.on_dial_rotate(id, dir),
            InputEvent::DialPress { id, down } => {
                if down {
                    self.on_dial_press(id);
                }
            }
            InputEvent::TouchDown { x } => {
                self.touch_active = true;
                self.touch_start = None;
                self.touch_last = (x.max(0), 0);
                self.touch_down = Some((x, Instant::now()));
                self.bar_tap_seen = false;
                self.scroll_start = self.scroll;
            }
            InputEvent::TouchMove { x, y } => {
                if self.touch_active {
                    if self.touch_start.is_none() {
                        self.touch_start = Some((x, y));
                    }
                    self.touch_last = (x, y);
                    self.on_touch_drag();
                }
            }
            InputEvent::TouchUp { x } => {
                // 抬起帧坐标更接近最终触点，优先用它做命中判定
                if self.touch_active && x >= 0 {
                    self.touch_last.0 = x;
                }
                self.finish_touch();
            }
            InputEvent::ModeChanged { control_bar } => {
                self.knob_mode = !control_bar;
                crate::log_info!(
                    "固件切换模式：{}",
                    if control_bar {
                        "Control Bar"
                    } else {
                        "旋钮模式"
                    }
                );
                self.cache.clear();
                self.refresh_touchbar();
            }
            InputEvent::BarTap { code, x } => self.on_bar_tap(code, x),
            InputEvent::Unknown { index, state } => {
                crate::log_info!("未知输入事件：idx=0x{:02X} state={}", index, state);
            }
        }
    }

    /// Control Bar 点击命中：index = (X + scroll - 25) / 152
    fn on_bar_tap(&mut self, code: u8, x: i32) {
        // 收到固件点击帧即视为本次触摸已由固件识别，抬起时不再走轻点兜底
        self.bar_tap_seen = true;
        if self.knob_mode {
            return;
        }
        if code == 0x39 {
            crate::log_info!("Control Bar 返回键（0x39），忽略");
            return;
        }
        let count = self.scene.touchbar.len() as i32;
        if count == 0 {
            return;
        }
        let idx = if x >= 0 {
            (x + self.scroll - 25) / BTN_STEP
        } else {
            code as i32 - 0x40
        };
        if idx < 0 || idx >= count {
            crate::log_info!(
                "Control Bar 点击越界：code=0x{:02X} x={} idx={}",
                code,
                x,
                idx
            );
            return;
        }
        if self.debouncer.should_ignore(Source::Bar(idx)) {
            let since = self
                .debouncer
                .since_last(Source::Bar(idx))
                .map(|d| d.as_millis())
                .unwrap_or(0);
            crate::log_info!(
                "Control Bar 第 {} 项 {} ms 内已响应（距上次 {} ms），忽略本次点击",
                idx + 1,
                crate::debounce::DEBOUNCE_WINDOW.as_millis(),
                since
            );
            return;
        }
        if let Some(def) = self.scene.touchbar.get(idx as usize).cloned() {
            crate::log_info!(
                "Control Bar 点击：code=0x{:02X} x={} -> 第 {} 项（{}）",
                code,
                x,
                idx + 1,
                def.name
            );
            let effect = actions::execute(&def, self.dry_run, 0, Trigger::Press);
            self.apply_effect(effect);
        }
    }

    fn on_key(&mut self, index: u8, down: bool) {
        if index == 0 || index > 10 {
            return;
        }
        // 记录上一帧状态，用于边沿判定：设备会在一次物理按下后
        // 延迟 1~2 秒重复上报"按下"帧，必须靠"抬起→按下"边沿去重
        let was_down = self.key_down[index as usize];
        self.key_down[index as usize] = down;
        // 动作绑定位置与图像渲染位置分开：上排(y1)对应配置 y2，下排(y2)对应配置 y1
        let pos = key_action_pos(index);
        // 多状态键按下/抬起时立即刷新该键（BAT → STP）
        if self
            .actions
            .get(&pos)
            .map(|a| a.states.len() > 1)
            .unwrap_or(false)
        {
            self.refresh_key(index);
        }
        if down {
            // 未收到抬起帧就再次上报"按下"，属于同一次物理按键的重复帧，
            // 无论延迟多久都直接忽略，避免动作被连续触发两次
            if was_down {
                crate::log_info!(
                    "按键 {}（图像槽位 {}）未收到抬起帧即重复上报，忽略本次触发",
                    index,
                    key_slot(index)
                );
                return;
            }
            if let Some(def) = self.actions.get(&pos).cloned() {
                // Information 控制器只做展示（官方不下发按键/触摸事件）
                if def.is_information() {
                    crate::log_info!(
                        "按键 {}（配置 {}）为 Information 动作，忽略触发",
                        index,
                        pos
                    );
                    return;
                }
                // 点击防抖：同一槽位在窗口内只响应一次（滑动与旋钮不受影响）
                if self.debouncer.should_ignore(Source::Key(index)) {
                    let since = self
                        .debouncer
                        .since_last(Source::Key(index))
                        .map(|d| d.as_millis())
                        .unwrap_or(0);
                    crate::log_info!(
                        "按键 {}（图像槽位 {}）{} ms 内已响应（距上次 {} ms），忽略本次触发",
                        index,
                        key_slot(index),
                        crate::debounce::DEBOUNCE_WINDOW.as_millis(),
                        since
                    );
                    return;
                }
                let action_key = if def.action_id.is_empty() {
                    def.uuid.clone()
                } else {
                    def.action_id.clone()
                };
                {
                    let mut set = self.running.lock().unwrap_or_else(|e| e.into_inner());
                    if !set.insert(action_key.clone()) {
                        crate::log_info!(
                            "按键 {}（配置 {}）的动作「{}」仍在执行，忽略本次触发",
                            index,
                            pos,
                            def.name
                        );
                        return;
                    }
                }
                crate::log_info!(
                    "按键 {}（图像槽位 {}，配置 {}）提交动作 {}",
                    index,
                    key_slot(index),
                    pos,
                    def.name
                );
                let tx = self.effect_tx.clone();
                let running = Arc::clone(&self.running);
                let dry = self.dry_run;
                let gen = self.page_generation;
                self.pool.submit(move || {
                    let effect = actions::execute(&def, dry, 0, Trigger::Press);
                    running
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&action_key);
                    let _ = tx.send(EffectMsg {
                        generation: gen,
                        effect,
                    });
                });
            } else {
                crate::log_info!(
                    "按键 {}（图像槽位 {}，配置 {}）未绑定动作",
                    index,
                    key_slot(index),
                    pos
                );
            }
        }
        // 按用户要求：按键操作不触发图像刷新，仅在切页时整页重绘
    }

    fn on_dial_rotate(&mut self, id: u8, dir: i8) {
        let pos = format!("{},0", id.saturating_sub(1));
        if let Some(def) = self.actions.get(&pos).cloned() {
            crate::log_info!(
                "旋钮 {} 旋转（{}），执行 {}",
                id,
                if dir > 0 { "顺时针" } else { "逆时针" },
                def.name
            );
            if def.uuid.to_lowercase().contains("profile.rotate") {
                // 官方在 ProfileUUID 为空时按方向循环切换场景
                self.cycle_scene(if dir > 0 { 1 } else { -1 });
                return;
            }
            let effect = actions::execute(&def, self.dry_run, 0, Trigger::Rotate(dir));
            self.apply_effect(effect);
        } else {
            crate::log_info!("旋钮 {} 旋转（未绑定）", id);
        }
    }

    fn on_dial_press(&mut self, id: u8) {
        let pos = format!("{},0", id.saturating_sub(1));
        if let Some(def) = self.actions.get(&pos).cloned() {
            crate::log_info!("旋钮 {} 按下，执行 {}", id, def.name);
            if def.uuid.to_lowercase().contains("profile.rotate") {
                self.cycle_scene(1);
                return;
            }
            let effect = actions::execute(&def, self.dry_run, 0, Trigger::Press);
            self.apply_effect(effect);
        }
    }

    /// 循环切换本设备可用的场景，dir=1 下一个、-1 上一个
    fn cycle_scene(&mut self, dir: i8) {
        if self.scene_list.len() <= 1 {
            crate::log_info!("没有其他可用场景（{} 个），忽略切换", self.scene_list.len());
            return;
        }
        let cur = self
            .scene_list
            .iter()
            .position(|p| p == &self.cfg.profile_dir)
            .unwrap_or(0) as i32;
        let next = (cur + dir as i32).rem_euclid(self.scene_list.len() as i32) as usize;
        if next as i32 == cur {
            return;
        }
        let path = self.scene_list[next].clone();
        match config::load_scene(&path) {
            Ok(scene) => {
                self.scene = scene;
                self.cfg.profile_dir = path;
                self.page_idx = 0;
                self.resolve_current_page();
                self.load_current_page();
                crate::log_info!("场景切换：{}", self.scene.name);
                self.refresh_all();
            }
            Err(e) => crate::log_warn!("场景切换失败：{}", e),
        }
    }

    fn on_touch_drag(&mut self) {
        if self.knob_mode {
            return;
        }
        let Some((sx, _)) = self.touch_start else {
            return;
        };
        let max = self.max_scroll();
        let offset = (self.scroll_start + (sx - self.touch_last.0)).clamp(0, max);
        if offset != self.scroll {
            self.scroll = offset;
            // 跟手刷新（约 60ms 节流）
            if self.last_bar_render.elapsed() > Duration::from_millis(60) && !self.no_bgpic {
                self.last_bar_render = Instant::now();
                if let Ok(png) = self.bar_png() {
                    self.emit(protocol::bgpic_frames(&png, 800, 130));
                }
            }
        }
    }

    fn finish_touch(&mut self) {
        if !self.touch_active {
            return;
        }
        self.touch_active = false;

        if !self.knob_mode {
            // Control Bar：横滑滚动按钮条，抬手吸附到 152px 网格
            let max = self.max_scroll();
            let snapped = (((self.scroll as f64) / (BTN_STEP as f64)).round() as i32 * BTN_STEP)
                .clamp(0, max);
            if snapped != self.scroll {
                self.scroll = snapped;
                if !self.no_bgpic {
                    if let Ok(png) = self.bar_png() {
                        self.emit(protocol::bgpic_frames(&png, 800, 130));
                    }
                }
            }
            self.finish_bar_tap_fallback();
            return;
        }

        let Some((sx, sy)) = self.touch_start else {
            return;
        };
        let dx = self.touch_last.0 - sx;
        let dy = self.touch_last.1 - sy;

        if dx.abs() > 60 && dy.abs() < 45 {
            // 旋钮模式：坐标方向与面板一致，x 增大表示向左滑
            if dx > 0 {
                self.switch_page(1);
            } else {
                self.switch_page(-1);
            }
        }
    }

    /// 轻点兜底：固件在触摸感应区分界附近可能只上报触摸按下/抬起、不生成 BarTap 点击帧，
    /// 此时按触点坐标与按住时长本地判定一次轻点，执行对应条目，保证点击不丢失
    fn finish_bar_tap_fallback(&mut self) {
        if self.bar_tap_seen {
            return;
        }
        let Some((down_x, down_at)) = self.touch_down.take() else {
            return;
        };
        let x = self.touch_last.0;
        if x < 0 || down_x < 0 {
            return;
        }
        if (x - down_x).abs() > TAP_MAX_MOVE || down_at.elapsed() > TAP_MAX_HOLD {
            return;
        }
        let count = self.scene.touchbar.len() as i32;
        if count == 0 {
            return;
        }
        let idx = (x + self.scroll - 25) / BTN_STEP;
        if idx < 0 || idx >= count {
            return;
        }
        if self.debouncer.should_ignore(Source::Bar(idx)) {
            let since = self
                .debouncer
                .since_last(Source::Bar(idx))
                .map(|d| d.as_millis())
                .unwrap_or(0);
            crate::log_info!(
                "触摸兜底点击：第 {} 项 {} ms 内已响应（距上次 {} ms），忽略",
                idx + 1,
                crate::debounce::DEBOUNCE_WINDOW.as_millis(),
                since
            );
            return;
        }
        if let Some(def) = self.scene.touchbar.get(idx as usize).cloned() {
            crate::log_info!("触摸兜底点击：x={} -> 第 {} 项（{}）", x, idx + 1, def.name);
            let effect = actions::execute(&def, self.dry_run, 0, Trigger::Press);
            self.apply_effect(effect);
        }
    }

    fn switch_page(&mut self, delta: i32) {
        if self.scene.pages.is_empty() {
            return;
        }
        let len = self.scene.pages.len() as i32;
        let next = ((self.page_idx as i32 + delta) % len + len) % len;
        self.page_idx = next as usize;
        crate::log_info!("切换到页面 {}/{}", self.page_idx + 1, len);
        self.load_current_page();
        self.refresh_all();
    }

    /// 处理动作线程回传的效果；页面代次不一致说明已切页，丢弃
    fn drain_effects(&mut self) {
        while let Ok(msg) = self.effect_rx.try_recv() {
            if msg.generation == self.page_generation {
                self.apply_effect(msg.effect);
            } else {
                crate::log_info!("动作完成时页面已切换，丢弃该动作的页面效果");
            }
        }
    }

    fn apply_effect(&mut self, effect: Effect) {
        match effect {
            Effect::None => {}
            Effect::NextPage => self.switch_page(1),
            Effect::PrevPage => self.switch_page(-1),
            Effect::GotoPage(target) => self.goto_page(&target),
            Effect::BackToParent => self.back_to_parent(),
            Effect::SwitchScene(uuid) => self.switch_scene(&uuid),
            Effect::BrightnessDelta(delta) => self.adjust_brightness(delta),
            Effect::DeviceSleepToggle => self.toggle_device_sleep(),
            Effect::Sequence(list) => {
                for e in list {
                    self.apply_effect(e);
                }
            }
        }
    }

    /// 跳转到指定页（页码或页面 UUID）
    fn goto_page(&mut self, target: &str) {
        if self.scene.pages.is_empty() {
            crate::log_warn!("场景没有页面，忽略跳转");
            return;
        }
        let idx = if let Ok(n) = target.trim().parse::<usize>() {
            // 页码从 1 开始；超出范围时取最后一页
            (n.saturating_sub(1)).min(self.scene.pages.len() - 1)
        } else if let Some(pos) = self.scene.pages.iter().position(|p| p == target) {
            pos
        } else {
            crate::log_warn!("未找到目标页面：{}", target);
            return;
        };
        self.page_idx = idx;
        crate::log_info!(
            "切换到页面 {}/{}",
            self.page_idx + 1,
            self.scene.pages.len()
        );
        self.load_current_page();
        self.refresh_all();
    }

    /// 返回场景根页
    fn back_to_parent(&mut self) {
        let scene_name = self
            .scene
            .dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        if let Some(root) = self.scene.pages.iter().position(|p| *p == scene_name) {
            if root != self.page_idx {
                self.page_idx = root;
                crate::log_info!("返回场景根页 {}/{}", root + 1, self.scene.pages.len());
                self.load_current_page();
                self.refresh_all();
                return;
            }
        }
        crate::log_info!("已在场景根页，忽略返回动作");
    }

    /// 调整设备亮度（增量）
    fn adjust_brightness(&mut self, delta: i32) {
        let next = (self.cfg.brightness as i32 + delta).clamp(0, 100) as u8;
        if next == self.cfg.brightness && !self.sleeping {
            return;
        }
        self.cfg.brightness = next;
        self.sleeping = false;
        self.emit(vec![protocol::lig(next)]);
        crate::log_info!("设备亮度调整为 {}", next);
    }

    /// 设备息屏切换（亮度 0 / 恢复）
    fn toggle_device_sleep(&mut self) {
        self.sleeping = !self.sleeping;
        let level = if self.sleeping {
            0
        } else {
            self.cfg.brightness
        };
        self.emit(vec![protocol::lig(level)]);
        crate::log_info!("设备息屏：{}", self.sleeping);
    }

    fn switch_scene(&mut self, uuid: &str) {
        let Some(parent) = self.scene.dir.parent() else {
            crate::log_warn!("无法定位场景根目录");
            return;
        };
        let Some(target) = resolve_scene_dir(parent, uuid) else {
            crate::log_warn!("目标场景不存在：{}", uuid);
            return;
        };
        match config::load_scene(&target) {
            Ok(scene) => {
                crate::log_info!("切换场景：{}", scene.name);
                self.scene = scene;
                self.resolve_current_page();
                self.load_current_page();
                self.cache.clear();
                self.refresh_all();
            }
            Err(e) => crate::log_error!("切换场景失败：{}", e),
        }
    }
}

/// 构建当前设备可用场景列表：按 manifest 的 DeviceUUID/序列号过滤，按创建时间排序
fn build_scene_list(cfg: &config::AppConfig, current: &Scene) -> Vec<PathBuf> {
    let Some(parent) = cfg.profile_dir.parent() else {
        return vec![current.dir.clone()];
    };
    let Ok(rd) = std::fs::read_dir(parent) else {
        return vec![current.dir.clone()];
    };
    let mut items: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if !path
            .extension()
            .map(|x| x.eq_ignore_ascii_case("sdProfile"))
            .unwrap_or(false)
        {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(path.join("manifest.json")) else {
            continue;
        };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let dev = json
            .get("DeviceUUID")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let sn = json
            .get("DeviceSerialNumber")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        // 设备必须匹配；旧配置没有 DeviceUUID 时兼容纳入
        let mut ok = dev.is_empty() || dev.eq_ignore_ascii_case(&cfg.device);
        if ok && !sn.is_empty() && !cfg.serial.is_empty() {
            ok = sn.eq_ignore_ascii_case(&cfg.serial);
        }
        if !ok {
            continue;
        }
        let time = entry
            .metadata()
            .and_then(|m| m.created().or_else(|_| m.modified()))
            .unwrap_or(std::time::UNIX_EPOCH);
        items.push((time, path));
    }
    items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut list: Vec<PathBuf> = items.into_iter().map(|(_, p)| p).collect();
    if !list.iter().any(|p| p == &current.dir) {
        list.push(current.dir.clone());
    }
    list
}

/// 根据 UUID/名称/目录名解析子场景目录：
/// 先按目录名直连（含 .sdProfile 后缀），再扫描 profiles 下 manifest 的 Name/DeviceUUID 匹配
fn resolve_scene_dir(parent: &Path, uuid: &str) -> Option<PathBuf> {
    let direct = parent.join(uuid);
    if direct.join("manifest.json").exists() {
        return Some(direct);
    }
    let with_ext = parent.join(format!("{}.sdProfile", uuid));
    if with_ext.join("manifest.json").exists() {
        return Some(with_ext);
    }
    let rd = std::fs::read_dir(parent).ok()?;
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir()
            || !path
                .extension()
                .map(|x| x.eq_ignore_ascii_case("sdProfile"))
                .unwrap_or(false)
        {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(path.join("manifest.json")) else {
            continue;
        };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let name = json.get("Name").and_then(|v| v.as_str()).unwrap_or("");
        let dev = json
            .get("DeviceUUID")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if name.eq_ignore_ascii_case(uuid) || dev.eq_ignore_ascii_case(uuid) {
            return Some(path);
        }
    }
    None
}

/// 按键编号（1..10）→ 配置位置（图像渲染用：上排 y1、下排 y2）
pub fn key_pos(key: u8) -> String {
    if key == 0 {
        return "0,0".to_string();
    }
    let x = (key - 1) % 5;
    let y = if key <= 5 { 1 } else { 2 };
    format!("{},{}", x, y)
}

/// 按键动作绑定位置：与图像渲染上下互换（上排 → 配置 y2，下排 → 配置 y1）
pub fn key_action_pos(key: u8) -> String {
    if key == 0 {
        return "0,0".to_string();
    }
    let x = (key - 1) % 5;
    let y = if key <= 5 { 2 } else { 1 };
    format!("{},{}", x, y)
}

/// 按键编号（1..10）→ 设备图像槽位（按用户实测标定）
/// 上排 1~5 → 6~10；下排 6~10 → 11~15（即 slot = key + 5）
pub fn key_slot(key: u8) -> u8 {
    key.saturating_add(5).min(15)
}
