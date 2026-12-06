// 场景配置数据结构与 manifest.json 解析
// 所有字段按需读取，缺失时使用默认值，保证兼容不同版本配置。

use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// 单个状态的外观定义（对应 manifest 的 States[]）
#[derive(Clone)]
pub struct StateDef {
    pub image: Option<String>,
    pub title: Option<String>,
    pub show_title: bool,
    pub title_color: [u8; 3],
    pub font_family: String,
    pub font_size: i32,
    pub bold: bool,
    pub underline: bool,
    pub alignment: String, // top / middle / bottom
}

impl Default for StateDef {
    fn default() -> Self {
        Self {
            image: None,
            title: None,
            show_title: true,
            title_color: [255, 255, 255],
            font_family: "Microsoft YaHei".to_string(),
            font_size: 20,
            bold: false,
            underline: false,
            alignment: "top".to_string(),
        }
    }
}

/// 一个可执行动作（按键/旋钮/触摸条条目）
#[derive(Clone, Default)]
pub struct ActionDef {
    pub uuid: String,
    pub name: String,
    pub controller: String,
    /// 官方清单的 Controllers 数组（实例里也常见单值 Controller）
    pub controllers: Vec<String>,
    /// 动作级默认图标（States[].Image 为空时的官方回退）
    pub icon: Option<String>,
    pub settings: Value,
    pub states: Vec<StateDef>,
    pub state_index: usize,
    /// 动作实例 ID（多动作轮播/切换等状态持久化使用）
    pub action_id: String,
    /// 属性检查器保存的用户标题（Settings.title），非空时覆盖 States[].Title
    pub title_override: Option<String>,
    /// 多动作子动作（来自动作对象的 Actions 数组）
    pub children: Vec<ActionDef>,
}

impl ActionDef {
    pub fn state(&self) -> StateDef {
        self.state_at(self.state_index)
    }

    /// 指定状态的外观：States[idx] + Settings.title / 动作级 Icon 回退
    pub fn state_at(&self, idx: usize) -> StateDef {
        let idx = idx.min(self.states.len().saturating_sub(1));
        let mut state = self.states.get(idx).cloned().unwrap_or_default();
        if let Some(title) = &self.title_override {
            state.title = Some(title.clone());
        }
        state
    }

    /// Information 控制器只做展示，官方不下发按键/触摸事件
    pub fn is_information(&self) -> bool {
        self.controller.eq_ignore_ascii_case("Information")
    }
}

/// 场景（根档案）
pub struct Scene {
    pub dir: PathBuf,
    pub name: String,
    pub current_page: Option<String>,
    pub pages: Vec<String>,
    pub root_actions: BTreeMap<String, ActionDef>,
    pub touchbar: Vec<ActionDef>,
    /// 触摸条滚动偏移（官方 Settings.widgetCurrX，通常为负值）
    pub touchbar_curr_x: i32,
    /// 场景所属设备（manifest DeviceUUID）
    pub device_uuid: String,
    /// 场景所属设备序列号（manifest DeviceSerialNumber）
    pub device_serial: String,
}

/// 读取 JSON：剥掉 UTF-8 BOM（部分导出场景带 BOM，serde_json 会直接报错）后解析
fn read_json(path: &Path) -> Result<Value, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("读取失败 {}: {}", path.display(), e))?;
    let text = text.trim_start_matches('\u{feff}').trim_start();
    if text.is_empty() {
        return Err(format!("配置为空 {}", path.display()));
    }
    serde_json::from_str(text).map_err(|e| format!("JSON 解析失败 {}: {}", path.display(), e))
}

/// 宽松字符串：字符串原样，数字/布尔转文本，其余忽略
fn text_of(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// 宽松非空字符串（去首尾空白）
fn text_nonempty(v: &Value) -> Option<String> {
    text_of(v)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 宽松整数：兼容 20、"20"、20.6、true（官方属性检查器会把数字写成字符串）
fn int_of(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.round() as i64)),
        Value::String(s) => s.trim().parse::<f64>().ok().map(|f| f.round() as i64),
        Value::Bool(b) => Some(*b as i64),
        _ => None,
    }
}

/// 宽松布尔：兼容 true、"true"、"1"、1
fn bool_of(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_i64().map(|n| n != 0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// 场景名等可能被国际化写成对象（{"zh_CN": "…"}），按语言回退
fn localized_text(v: &Value) -> Option<String> {
    match v {
        Value::Object(map) => ["zh_CN", "zh-CN", "en", "en_US"]
            .iter()
            .find_map(|k| map.get(*k).and_then(text_nonempty))
            .or_else(|| map.values().find_map(text_nonempty)),
        _ => text_nonempty(v),
    }
}

/// Settings.titleParameters：属性检查器保存的标题参数，作为 States[] 的默认值
fn title_params_base(settings: &Value) -> StateDef {
    let mut base = StateDef::default();
    let Some(tp) = settings.get("titleParameters") else {
        return base;
    };
    if let Some(s) = tp.get("fontFamily").and_then(text_nonempty) {
        base.font_family = s;
    }
    if let Some(n) = tp.get("fontSize").and_then(int_of) {
        base.font_size = (n as i32).clamp(1, 200);
    }
    if let Some(s) = tp.get("fontStyle").and_then(text_nonempty) {
        base.bold = s.to_lowercase().contains("bold");
    }
    if let Some(b) = tp.get("fontUnderline").and_then(bool_of) {
        base.underline = b;
    }
    if let Some(b) = tp.get("showTitle").and_then(bool_of) {
        base.show_title = b;
    }
    if let Some(s) = tp.get("titleAlignment").and_then(text_nonempty) {
        base.alignment = s.to_lowercase();
    }
    if let Some(c) = tp.get("titleColor").and_then(text_nonempty) {
        base.title_color = parse_color(&c);
    }
    base
}

/// 解析单个状态：以 base 为默认值，再用 States[] 中实际存在的字段覆盖
fn parse_state(v: &Value, base: &StateDef) -> StateDef {
    let mut state = base.clone();
    if let Some(s) = v.get("Image").and_then(text_nonempty) {
        state.image = Some(s);
    }
    if let Some(s) = v.get("Title").and_then(text_nonempty) {
        state.title = Some(s);
    }
    if let Some(b) = v.get("ShowTitle").and_then(bool_of) {
        state.show_title = b;
    }
    if let Some(c) = v.get("TitleColor").and_then(text_nonempty) {
        state.title_color = parse_color(&c);
    }
    if let Some(s) = v.get("FontFamily").and_then(text_nonempty) {
        state.font_family = s;
    }
    if let Some(n) = v.get("FontSize").and_then(int_of) {
        state.font_size = (n as i32).clamp(1, 200);
    }
    if let Some(s) = v.get("FontStyle").and_then(text_nonempty) {
        state.bold = s.to_lowercase().contains("bold");
    }
    if let Some(b) = v.get("FontUnderline").and_then(bool_of) {
        state.underline = b;
    }
    if let Some(s) = v.get("TitleAlignment").and_then(text_nonempty) {
        state.alignment = s.to_lowercase();
    }
    state
}

/// 颜色解析：支持 "#RRGGBB" 与 Qt 的 "#AARRGGBB"
/// 按字节取值：配置里的颜色值可能含非 ASCII 字符，按字符下标切片会 panic
pub fn parse_color(text: &str) -> [u8; 3] {
    let s = text.trim().trim_start_matches('#').as_bytes();
    // 8 位为 Qt 的 #AARRGGBB，跳过前 2 位透明度
    let hex = if s.len() == 8 { &s[2..] } else { s };
    if hex.len() >= 6 {
        let r = u8::from_str_radix(&String::from_utf8_lossy(&hex[0..2]), 16).unwrap_or(255);
        let g = u8::from_str_radix(&String::from_utf8_lossy(&hex[2..4]), 16).unwrap_or(255);
        let b = u8::from_str_radix(&String::from_utf8_lossy(&hex[4..6]), 16).unwrap_or(255);
        [r, g, b]
    } else {
        [255, 255, 255]
    }
}

/// 解析单个动作对象
pub fn parse_action(v: &Value) -> ActionDef {
    let settings = v.get("Settings").cloned().unwrap_or(Value::Null);
    let base = title_params_base(&settings);
    let states = v
        .get("States")
        .and_then(|x| x.as_array())
        .map(|arr| arr.iter().map(|s| parse_state(s, &base)).collect())
        .unwrap_or_default();
    let state_index = v.get("State").and_then(int_of).unwrap_or(0).max(0) as usize;
    let children = v
        .get("Actions")
        .and_then(|x| x.as_array())
        .map(|arr| arr.iter().map(parse_action).collect())
        .unwrap_or_default();
    let mut controllers: Vec<String> = v
        .get("Controllers")
        .and_then(|x| x.as_array())
        .map(|arr| arr.iter().filter_map(text_nonempty).collect())
        .unwrap_or_default();
    // 实例上的单值 Controller 优先级最高（同一动作可声明多种控制器）
    let instance_controller = v.get("Controller").and_then(text_nonempty);
    if let Some(c) = &instance_controller {
        if !controllers.iter().any(|x| x.eq_ignore_ascii_case(c)) {
            controllers.push(c.clone());
        }
    }
    ActionDef {
        uuid: v.get("UUID").and_then(text_of).unwrap_or_default(),
        name: v.get("Name").and_then(localized_text).unwrap_or_default(),
        controller: instance_controller
            .or_else(|| controllers.first().cloned())
            .unwrap_or_else(|| "Keypad".to_string()),
        controllers,
        icon: v.get("Icon").and_then(text_nonempty),
        states,
        state_index,
        action_id: v.get("ActionID").and_then(text_of).unwrap_or_default(),
        title_override: settings.get("title").and_then(text_nonempty),
        settings,
        children,
    }
}

/// 遍历 Actions：标准写法是 {"0,1": {...}} 映射；少数导出为数组时按 5 列网格换算坐标
fn for_each_action<F: FnMut(String, &Value)>(actions: &Value, mut f: F) {
    match actions {
        Value::Object(map) => {
            for (key, value) in map {
                if value.is_object() {
                    f(key.clone(), value);
                }
            }
        }
        Value::Array(list) => {
            for (idx, value) in list.iter().enumerate() {
                if value.is_object() {
                    f(format!("{},{}", idx % 5, idx / 5), value);
                }
            }
        }
        _ => {}
    }
}

/// 解析 Pages：支持 {Current, Pages[]}、纯数组、单字符串
fn parse_pages(v: Option<&Value>) -> (Option<String>, Vec<String>) {
    match v {
        Some(Value::Object(map)) => {
            let current = map.get("Current").and_then(text_nonempty);
            let list = map
                .get("Pages")
                .and_then(|x| x.as_array())
                .map(|arr| arr.iter().filter_map(text_nonempty).collect())
                .unwrap_or_default();
            (current, list)
        }
        Some(Value::Array(arr)) => (None, arr.iter().filter_map(text_nonempty).collect()),
        _ => (None, Vec::new()),
    }
}

/// 加载场景（根 manifest）
pub fn load_scene(dir: &Path) -> Result<Scene, String> {
    let path = dir.join("manifest.json");
    let json = read_json(&path)?;
    if !json.is_object() {
        return Err(format!("场景结构不是对象 {}", path.display()));
    }
    let mut root_actions = BTreeMap::new();
    let mut touchbar = Vec::new();
    let mut touchbar_curr_x = 0i32;
    if let Some(actions) = json.get("Actions") {
        if let Some(tb) = actions.get("touchbar") {
            if let Some(list) = tb.get("Actions").and_then(|x| x.as_array()) {
                touchbar = list.iter().map(parse_action).collect();
            }
            if let Some(v) = tb
                .get("Settings")
                .and_then(|s| s.get("widgetCurrX"))
                .and_then(int_of)
            {
                touchbar_curr_x = v as i32;
            }
        }
        for_each_action(actions, |key, value| {
            if key != "touchbar" {
                root_actions.insert(key, parse_action(value));
            }
        });
    }
    let (current_page, pages) = parse_pages(json.get("Pages"));
    let name = json
        .get("Name")
        .and_then(localized_text)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            dir.file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_default();
    Ok(Scene {
        dir: dir.to_path_buf(),
        name,
        current_page,
        pages,
        root_actions,
        touchbar,
        touchbar_curr_x,
        device_uuid: json.get("DeviceUUID").and_then(text_of).unwrap_or_default(),
        device_serial: json
            .get("DeviceSerialNumber")
            .and_then(text_of)
            .unwrap_or_default(),
    })
}

/// 加载子页面动作
pub fn load_page_actions(dir: &Path) -> Result<BTreeMap<String, ActionDef>, String> {
    let path = dir.join("manifest.json");
    let json = read_json(&path)?;
    let mut map = BTreeMap::new();
    if let Some(actions) = json.get("Actions") {
        for_each_action(actions, |key, value| {
            if key != "touchbar" {
                map.insert(key, parse_action(value));
            }
        });
    }
    Ok(map)
}

#[cfg(test)]
#[allow(non_snake_case)]
mod tests {
    use super::*;

    /// 多动作子项与延时解析
    #[test]
    fn 多动作子项解析正确() {
        let json: Value = serde_json::from_str(
            r#"{
                "ActionID": "routine-1",
                "UUID": "com.hotspot.streamdock.multiactions.routine",
                "Name": "Multi Action",
                "Settings": { "enablingCycle": true, "cycleNumber": 2, "cycleDelay": 500 },
                "Actions": [
                    {
                        "ActionID": "child-1",
                        "UUID": "com.hotspot.streamdock.mouse.event",
                        "Name": "Mouse event",
                        "Settings": { "delay": 800, "mouseEventIndex": 0, "xCoordinate": 100, "yCoordinate": 200 }
                    },
                    {
                        "ActionID": "child-2",
                        "UUID": "com.hotspot.streamdock.multiactions.delay",
                        "Name": "Delay",
                        "Settings": { "delay": 1000 }
                    }
                ]
            }"#,
        )
        .unwrap();
        let def = parse_action(&json);
        assert_eq!(def.action_id, "routine-1");
        assert_eq!(def.children.len(), 2);
        assert_eq!(def.children[0].action_id, "child-1");
        assert_eq!(
            def.children[0]
                .settings
                .get("delay")
                .and_then(|v| v.as_i64()),
            Some(800)
        );
        assert_eq!(
            def.children[1].uuid,
            "com.hotspot.streamdock.multiactions.delay"
        );
    }

    /// 官方属性检查器会把 FontSize 写成字符串（真实配置中 "10"/"16"）：必须按数字解读
    #[test]
    fn 字号字符串可解析() {
        let json: Value = serde_json::from_str(
            r#"{"UUID":"x","States":[{"FontSize":"11","TitleAlignment":"bottom"}]}"#,
        )
        .unwrap();
        let def = parse_action(&json);
        assert_eq!(def.state().font_size, 11);
        assert_eq!(def.state().alignment, "bottom");
    }

    /// Settings.title 覆盖 States.Title；titleParameters 补齐 States 缺失的字体/颜色
    #[test]
    fn 用户标题与标题参数覆盖状态() {
        let json: Value = serde_json::from_str(
            r##"{
                "UUID":"com.mirabox.streamdock.time.action1",
                "Settings":{
                    "title":"深圳宝安",
                    "titleParameters":{
                        "fontFamily":"HarmonyOS Sans","fontSize":"13","fontStyle":"Regular",
                        "showTitle":true,"titleAlignment":"bottom","titleColor":"#00ff00"
                    }
                },
                "States":[{"Image":"a.png","Title":"","FontSize":11}]
            }"##,
        )
        .unwrap();
        let def = parse_action(&json);
        let st = def.state();
        assert_eq!(st.title.as_deref(), Some("深圳宝安"));
        assert_eq!(st.font_size, 11, "States 中的显式字号优先");
        assert_eq!(st.font_family, "HarmonyOS Sans");
        assert_eq!(st.title_color, [0, 255, 0]);
        assert_eq!(st.alignment, "bottom");
    }

    /// 导出的场景可能带 BOM；Actions 也可能是数组而非坐标映射
    #[test]
    fn 带BOM与数组形式场景可加载() {
        let dir = std::env::temp_dir().join(format!("n4pro_manifest_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let body = r#"{"Name":"测试场景","Pages":["p1"],"Actions":[{"UUID":"a","States":[{"Title":"A"}]},{"UUID":"b","States":[{"Title":"B"}]}]}"#;
        std::fs::write(dir.join("manifest.json"), format!("\u{feff}{}", body)).unwrap();
        let scene = load_scene(&dir).unwrap();
        assert_eq!(scene.name, "测试场景");
        assert_eq!(scene.pages, vec!["p1".to_string()]);
        assert_eq!(scene.current_page, None);
        assert_eq!(scene.root_actions["0,0"].uuid, "a");
        assert_eq!(scene.root_actions["1,0"].uuid, "b");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 实例用单值 Controller，清单用 Controllers 数组；Information 只做展示
    #[test]
    fn 控制器字段兼容单值与数组() {
        let json: Value = serde_json::from_str(
            r#"{"UUID":"x","Controllers":["Keypad","Knob"],"Controller":"Knob","States":[]}"#,
        )
        .unwrap();
        let def = parse_action(&json);
        assert_eq!(def.controller, "Knob");
        assert!(def.controllers.iter().any(|c| c == "Keypad"));

        let info: Value =
            serde_json::from_str(r#"{"Controller":"Information","States":[]}"#).unwrap();
        assert!(parse_action(&info).is_information());
    }

    /// 真实场景自检（默认忽略）：设置 N4PRO_PROFILE_ROOT 指向官方 profiles 目录后
    /// 运行 `cargo test -- --ignored 真实场景全量解读自检`
    #[test]
    #[ignore]
    fn 真实场景全量解读自检() {
        let Ok(root) = std::env::var("N4PRO_PROFILE_ROOT") else {
            return;
        };
        let mut files = Vec::new();
        collect_manifests(Path::new(&root), &mut files);
        assert!(!files.is_empty(), "未找到 manifest.json");
        let mut scenes = 0usize;
        let mut actions = 0usize;
        let mut with_title = 0usize;
        for file in &files {
            let json = read_json(file).unwrap_or_else(|e| panic!("{}: {}", file.display(), e));
            if json.get("Pages").is_some() {
                scenes += 1;
            }
            if let Some(v) = json.get("Actions") {
                for_each_action(v, |_key, a| {
                    actions += 1;
                    if parse_action(a).state().title.is_some() {
                        with_title += 1;
                    }
                });
            }
        }
        eprintln!(
            "场景文件 {}，含 Pages 的根 {}，动作 {}，可显示标题 {}",
            files.len(),
            scenes,
            actions,
            with_title
        );
        assert!(actions > 0, "未解析出任何动作");
    }

    fn collect_manifests(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_manifests(&path, out);
            } else if path.file_name().and_then(|s| s.to_str()) == Some("manifest.json") {
                out.push(path);
            }
        }
    }

    /// 触摸条滚动偏移可能是字符串（widgetCurrX）
    #[test]
    fn 触摸条滚动偏移宽松解析() {
        let dir = std::env::temp_dir().join(format!("n4pro_touchbar_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let body = r#"{"Name":"s","Actions":{"touchbar":{"Settings":{"widgetCurrX":"-152"},"Actions":[]}}}"#;
        std::fs::write(dir.join("manifest.json"), body).unwrap();
        let scene = load_scene(&dir).unwrap();
        assert_eq!(scene.touchbar_curr_x, -152);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 颜色值含非 ASCII 字符时不得 panic（旧实现按字符下标切片会在此崩溃）
    #[test]
    fn 颜色含多字节字符不崩溃() {
        assert_eq!(parse_color("#一二三"), [255, 255, 255]);
        assert_eq!(parse_color("#中文"), [255, 255, 255]);
        assert_eq!(parse_color(""), [255, 255, 255]);
        // 正常值不受影响
        assert_eq!(parse_color("#00ff00"), [0, 255, 0]);
        assert_eq!(parse_color("#FF00FF00"), [0, 255, 0]);
    }
}
