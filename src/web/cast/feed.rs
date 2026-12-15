//! 桌面复制的进程内共享。
//!
//! Windows 只允许**一个进程对同一块显示器建一份**桌面复制：第二次 `DuplicateOutput`
//! 直接 `E_INVALIDARG`（实测 `0x80070057`，释放第一份后又能建）。网页投屏和 V5 投手机
//! 各自 `Duplicator::new(0)`，两条同时开时后起的那条必然失败、永久退回 xcap 逐帧抓屏
//! （30~40ms/帧，帧率被压在 22fps 上下）——这就是「手机在看、网页也开始卡」的来源。
//!
//! 所以这里把「谁抓屏」和「谁用帧」拆开：先到的当 owner，真正建桌面复制并 `publish`；
//! 后到的只从共享槽取同一帧（`Arc` 传引用，不复制那 14.7MB）。owner 退出或失联超过
//! `STALE_AFTER` 时，订阅者会接管所有权自己建会话。
//!
//! `Feed` 是同一会话的句柄，可以随意 `clone`（引用计数，不额外占订阅位）：订阅方接管
//! 成 owner 时要换掉整个 `Capture`，但所有权必须留在同一个订阅位上。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// owner 多久没碰这一槽就算已经没了（正常时每轮 16ms 心跳一次）。
const STALE_AFTER: Duration = Duration::from_secs(1);

/// 一帧共享画面。`bgra` 标出通道顺序：桌面复制给 BGRA，xcap 兜底给 RGBA。
pub(crate) struct Fed {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) pixels: Arc<Vec<u8>>,
    pub(crate) bgra: bool,
}

struct State {
    /// `(序号, 帧)`：序号变化即为新帧。
    frame: Option<(u64, Arc<Fed>)>,
    /// owner 最近一次心跳。
    beat: Instant,
    /// owner 最近一次**发布新帧**的时刻（`Idle` 心跳不刷新它）。
    posted: Option<Instant>,
    /// 当前 owner 的 id，0 表示无主。
    owner: u64,
    /// 挂在这块显示器上的会话数（含 owner）。
    members: usize,
    next_id: u64,
}

impl State {
    fn new() -> Self {
        Self { frame: None, beat: Instant::now(), posted: None, owner: 0, members: 0, next_id: 1 }
    }
}

fn registry() -> &'static Mutex<HashMap<usize, Arc<Mutex<State>>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<usize, Arc<Mutex<State>>>>> = OnceLock::new();
    REGISTRY.get_or_init(Mutex::default)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 一条投屏会话在这块显示器上的订阅位。句柄本身可以复制。
struct Inner {
    index: usize,
    id: u64,
    state: Arc<Mutex<State>>,
    owner: AtomicBool,
    seen: AtomicU64,
}

/// 会话侧的共享抓屏句柄。
#[derive(Clone)]
pub(crate) struct Feed {
    inner: Arc<Inner>,
}

impl Feed {
    /// 挂到 `index` 号显示器上。无主（或原主失联）则自己当 owner。
    pub(crate) fn open(index: usize) -> Self {
        let state = { lock(registry()).entry(index).or_insert_with(|| Arc::new(Mutex::new(State::new()))).clone() };
        let mut inner = lock(&state);
        inner.members += 1;
        let takeover = inner.owner == 0 || inner.beat.elapsed() > STALE_AFTER;
        inner.next_id += 1;
        let id = inner.next_id;
        if takeover {
            inner.owner = id;
            inner.beat = Instant::now();
        }
        drop(inner);
        Self { inner: Arc::new(Inner { index, id, state, owner: AtomicBool::new(takeover), seen: AtomicU64::new(0) }) }
    }

    /// 这一路是否需要自己抓屏。
    pub(crate) fn is_owner(&self) -> bool {
        self.inner.owner.load(Ordering::Acquire)
    }

    /// 是否只有本会话挂在这块显示器上。生产路径不用它做判据（门禁看 `since_post`），
    /// 只用来验证「同一会话的句柄复制不额外占订阅位」这条计数规则。
    #[cfg(test)]
    pub(crate) fn solo(&self) -> bool {
        lock(&self.inner.state).members <= 1
    }

    /// owner 上一次发布新帧距今多久，从没发过返回 `None`。
    ///
    /// 这是采集侧的省力判据：编码侧还没消化上一帧、而刚发出去那一帧还在一拍之内，就再等
    /// 一会儿——多一次抓屏只是一份 14.7MB 的 GPU→内存拷贝，144Hz 面板上白烧大半个核。
    /// 但订阅者最多只能等一拍：超过一拍没新帧就照抓，否则人多时会把另一路投屏饿住。
    pub(crate) fn since_post(&self) -> Option<Duration> {
        lock(&self.inner.state).posted.map(|at| at.elapsed())
    }

    /// owner 心跳：即便桌面静止没出新帧，也要让订阅者知道 owner 还活着。
    pub(crate) fn heartbeat(&self) {
        lock(&self.inner.state).beat = Instant::now();
    }

    /// owner 发布一帧。
    pub(crate) fn publish(&self, frame: Fed) {
        let mut inner = lock(&self.inner.state);
        let seq = inner.frame.as_ref().map(|(seq, _)| *seq).unwrap_or(0) + 1;
        let now = Instant::now();
        inner.frame = Some((seq, Arc::new(frame)));
        inner.beat = now;
        inner.posted = Some(now);
    }

    /// 订阅者取「自上次以来最新的一帧」，没有新帧返回 `None`。
    pub(crate) fn take(&self) -> Option<Arc<Fed>> {
        let inner = lock(&self.inner.state);
        let (seq, frame) = inner.frame.clone()?;
        if self.inner.seen.swap(seq, Ordering::AcqRel) == seq {
            return None;
        }
        Some(frame)
    }

    /// 订阅者发现 owner 失联时尝试接管；抢到所有权返回 `true`（此后该自己建会话了）。
    pub(crate) fn claim(&self) -> bool {
        let mut inner = lock(&self.inner.state);
        if inner.owner != 0 && inner.beat.elapsed() <= STALE_AFTER {
            return false;
        }
        inner.owner = self.inner.id;
        inner.beat = Instant::now();
        self.inner.owner.store(true, Ordering::Release);
        true
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        let mut inner = lock(&self.state);
        inner.members = inner.members.saturating_sub(1);
        if inner.owner == self.id {
            inner.owner = 0;
            // 交班：让还挂着的订阅者立刻能接管（否则它们要等满 STALE_AFTER）
            inner.beat = Instant::now() - STALE_AFTER;
        }
        if inner.members == 0 {
            inner.frame = None;
            inner.posted = None;
            if let Ok(mut table) = registry().lock() {
                if table.get(&self.index).map(|slot| Arc::ptr_eq(slot, &self.state)).unwrap_or(false) {
                    table.remove(&self.index);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fed(tag: u8) -> Fed {
        Fed { width: 4, height: 2, pixels: Arc::new(vec![tag; 8]), bgra: true }
    }

    /// 先到的当 owner、后到的只订阅；owner 退出后订阅者能接管。
    /// 这就是「手机在看、网页不再退回 xcap」那条路径的最小复现。
    #[test]
    fn the_first_holder_grabs_and_the_rest_subscribe() {
        let index = 97;
        let owner = Feed::open(index);
        assert!(owner.is_owner(), "第一个挂上来的必须自己抓");
        let sub = Feed::open(index);
        assert!(!sub.is_owner(), "第二个不能再建桌面复制（同进程必败）");
        assert!(!owner.solo() && !sub.solo(), "两条会话挂着时谁都不算独占");

        assert!(owner.since_post().is_none(), "还没发过帧时采集侧该立刻抓第一帧");
        owner.publish(fed(1));
        // 采集侧的省力判据：刚发出去的帧还在一拍之内，编码侧落后时就不必再拷一份
        assert!(owner.since_post().is_some_and(|age| age < Duration::from_millis(50)));
        let frame = sub.take().expect("订阅者应拿到 owner 那一帧");
        assert_eq!(&frame.pixels[..], &[1u8; 8][..]);
        assert!(sub.take().is_none(), "同一帧不该重复交付");
        // 后挂上来的订阅者第一拍就能拿到最新帧（否则要空等一整个心跳周期）
        let late = Feed::open(index);
        assert!(!late.is_owner());
        assert_eq!(&late.take().expect("新订阅者应立刻拿到当前帧").pixels[..], &[1u8; 8][..]);
        assert!(late.take().is_none());

        // owner 还在心跳时，订阅者不能抢所有权
        owner.heartbeat();
        assert!(!sub.claim(), "owner 活着时不许接管");
        drop(owner);
        assert!(sub.claim(), "owner 退出后立刻交班");
        assert!(sub.is_owner());
    }

    /// 同一会话的句柄复制不额外占订阅位，槽位归零后登记表要干净。
    #[test]
    fn cloning_a_handle_does_not_double_count() {
        let index = 98;
        let first = Feed::open(index);
        let same = first.clone();
        assert!(same.is_owner());
        assert!(first.solo() && same.solo(), "同一会话的两个句柄算一个订阅位");
        drop(same);
        assert!(first.solo());
        let n = lock(registry()).get(&index).map(|s| lock(s).members).unwrap_or(0);
        drop(first);
        assert_eq!(n, 1);
        assert!(!lock(registry()).contains_key(&index), "全部退订后登记表不留槽");
    }
}
