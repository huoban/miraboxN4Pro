// 点击防抖：同一触发源在时间窗内只响应一次
// 适用范围：图像槽位按键、Control Bar 点击（含本地轻点兜底）
// 不适用：上下左右滑动、旋钮旋转/按下（这些需要连续响应）

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// 防抖时间窗：同一触发源在此期间内的重复触发被忽略
/// 取 2.5 秒：设备在一次物理按键后 0.4~1.9 秒内会重复上报 1~4 帧，
/// 最晚实测 1869ms，原 2 秒窗口仅余 131ms，抖动时会被误判为新按键而重复执行
pub const DEBOUNCE_WINDOW: Duration = Duration::from_millis(2500);

/// 触发源标识：区分按键槽位与 Control Bar 条目，避免不同来源互相抑制
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    /// 图像槽位按键（index 1..10）
    Key(u8),
    /// Control Bar 条目（idx 从 0 开始）
    Bar(i32),
}

/// 按触发源记录上次响应时刻
#[derive(Default)]
pub struct Debouncer {
    last: HashMap<Source, Instant>,
}

impl Debouncer {
    pub fn new() -> Self {
        Self::default()
    }

    /// 判定是否应忽略本次触发；允许触发时记录当前时刻
    /// 返回 true 表示在窗口内已被响应过，本次应忽略
    pub fn should_ignore(&mut self, source: Source) -> bool {
        let now = Instant::now();
        match self.last.get(&source) {
            Some(&prev) if now.duration_since(prev) < DEBOUNCE_WINDOW => true,
            _ => {
                self.last.insert(source, now);
                false
            }
        }
    }

    /// 距离上次响应已过去的时长（用于日志）
    pub fn since_last(&self, source: Source) -> Option<Duration> {
        self.last.get(&source).map(|t| t.elapsed())
    }

    /// 只清空 Control Bar 记录（切场景/切页时调用，避免跨页面残留抑制）
    /// 按键记录必须保留：设备会在一次物理按下后重复上报"按下"帧，
    /// 切页时清空会让这些重复帧失去抑制，导致同一次按键触发两次动作
    pub fn clear_bar(&mut self) {
        self.last.retain(|source, _| !matches!(source, Source::Bar(_)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 同一来源窗口内只响应一次() {
        let mut d = Debouncer::new();
        assert!(!d.should_ignore(Source::Key(1)));
        assert!(d.should_ignore(Source::Key(1)));
        assert!(d.should_ignore(Source::Key(1)));
    }

    #[test]
    fn 不同来源互不影响() {
        let mut d = Debouncer::new();
        assert!(!d.should_ignore(Source::Key(1)));
        // 另一个按键不受影响
        assert!(!d.should_ignore(Source::Key(2)));
        // 按键与 Control Bar 条目互不影响
        assert!(!d.should_ignore(Source::Bar(0)));
        assert!(!d.should_ignore(Source::Bar(1)));
        // 各自仍被抑制
        assert!(d.should_ignore(Source::Key(1)));
        assert!(d.should_ignore(Source::Key(2)));
        assert!(d.should_ignore(Source::Bar(0)));
    }

    #[test]
    fn 清空后重新响应且保留按键记录() {
        let mut d = Debouncer::new();
        assert!(!d.should_ignore(Source::Bar(3)));
        assert!(d.should_ignore(Source::Bar(3)));
        assert!(!d.should_ignore(Source::Key(2)));
        d.clear_bar();
        assert!(!d.should_ignore(Source::Bar(3)));
        // 按键记录不被切页清空，重复上报的按下帧仍被抑制
        assert!(d.should_ignore(Source::Key(2)));
    }

    #[test]
    fn 窗口过期后重新响应() {
        let mut d = Debouncer::new();
        assert!(!d.should_ignore(Source::Key(5)));
        // 手动把上次时刻推到窗口之外
        d.last.insert(
            Source::Key(5),
            Instant::now() - DEBOUNCE_WINDOW - Duration::from_millis(1),
        );
        assert!(!d.should_ignore(Source::Key(5)));
    }
}
