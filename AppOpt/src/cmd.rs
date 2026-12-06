//! Web → 主循环的命令通道（3.4.0 beta14 / T4）。
//!
//! 改动配置的 HTTP handler 过去直接调 `config::config_reload_now()`：解析在
//! Web 线程里跑，与主循环对 `CURRENT_CONFIG` 的「取快照 → 用一轮」交错。
//! 单次重载由 `RELOAD_LOCK` 串行化，不会内存错乱；问题在**语义**——handler
//! 重载完立刻回执，主循环可能还在用上一份 `cfg` 跑完这一轮，用户看到
//! 「已保存」而这一轮仍按旧规则绑核，下一轮才换。
//!
//! 现在把重载交给主循环：handler 投递 `Cmd::Reload`，等主循环确认已发布
//! 新快照再回执。主循环每轮开头 drain 一次（eBPF 模式最多等 200 ms、
//! proc 模式 100 ms），回执延迟有上界；主循环没起来或卡住时按超时退回
//! 同步重载，保存语义不变。
//!
//! 刻意只做「重载」一种命令：`log_set` 需要立刻回读 `source_label()`，
//! 其余动作（刷新、改基线）不在热路径上，收进通道只会多一层等待。

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::time::Duration;

/// 等主循环确认的上限。主循环空闲时 100–200 ms 一轮，2 秒足够覆盖
/// 「正在跑一轮同步」的情况；超时说明主循环异常，交给调用方退回同步路径
pub const RELOAD_WAIT: Duration = Duration::from_secs(2);

pub enum Cmd {
    /// 重新读配置并发布新快照。确认值在主循环完成发布之后才发出
    Reload(Sender<()>),
}

/// 主循环注册的发送端。`None` = 主循环还没起来（启动早期）或已退出
static TX: Mutex<Option<Sender<Cmd>>> = Mutex::new(None);

/// 主循环启动时调用一次，把发送端交给 Web 线程
pub fn install(tx: Sender<Cmd>) {
    if let Ok(mut g) = TX.lock() {
        *g = Some(tx);
    }
}

/// 投递一条命令。通道不存在或主循环已退出时返回 false
pub fn post(cmd: Cmd) -> bool {
    match TX.lock() {
        Ok(g) => g.as_ref().is_some_and(|tx| tx.send(cmd).is_ok()),
        Err(_) => false,
    }
}

/// 用给定发送端请求一次重载并等确认。抽成独立函数，测试不必动全局状态
pub fn reload_with(tx: &Sender<Cmd>, timeout: Duration) -> bool {
    let (ack_tx, ack_rx) = mpsc::channel();
    if tx.send(Cmd::Reload(ack_tx)).is_err() {
        return false;
    }
    match ack_rx.recv_timeout(timeout) {
        Ok(()) => true,
        Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => false,
    }
}

/// Web handler 用：请主循环重载并等确认。返回 false 表示「没等到」，
/// 调用方应自行同步重载（启动早期、退出中、主循环异常三种情况）
pub fn reload() -> bool {
    let Ok(g) = TX.lock() else { return false };
    match g.as_ref() {
        Some(tx) => reload_with(tx, RELOAD_WAIT),
        None => false,
    }
}

/// 主循环每轮开头调用：处理已到达的命令。返回是否处理过（诊断可用）
pub fn drain(rx: &Receiver<Cmd>) -> usize {
    let mut n = 0;
    while let Ok(cmd) = rx.try_recv() {
        match cmd {
            Cmd::Reload(ack) => {
                // 确认必须在发布之后：handler 拿到 ack 就会去读 `current_cfg()`
                crate::config::config_reload_now();
                let _ = ack.send(());
            }
        }
        n += 1;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reload_with_waits_for_ack() {
        let (tx, rx) = mpsc::channel();
        let h = std::thread::spawn(move || {
            if let Ok(Cmd::Reload(ack)) = rx.recv() {
                let _ = ack.send(());
            }
        });
        assert!(reload_with(&tx, Duration::from_millis(500)));
        let _ = h.join();
    }

    #[test]
    fn reload_with_times_out_when_engine_does_not_ack() {
        let (tx, _rx) = mpsc::channel();
        // 没有接收端消费，确认永远不会来
        assert!(!reload_with(&tx, Duration::from_millis(50)));
    }

    #[test]
    fn reload_with_reports_closed_channel() {
        let (tx, rx) = mpsc::channel();
        drop(rx);
        assert!(!reload_with(&tx, Duration::from_millis(50)));
    }

    #[test]
    fn drain_replies_before_returning() {
        let (tx, rx) = mpsc::channel();
        let (ack_tx, ack_rx) = mpsc::channel();
        tx.send(Cmd::Reload(ack_tx)).unwrap();
        // 不真的重载配置：drain 里那条调用在测试环境没有配置文件，
        // 但它必须先回执——这里用超时保证「回执在 drain 返回前发出」
        let n = drain(&rx);
        assert_eq!(n, 1);
        assert!(ack_rx.recv_timeout(Duration::from_millis(50)).is_ok());
    }
}
