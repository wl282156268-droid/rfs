//! 服务器端的内存缓存：文件属性、目录列表、文件内容块、文件“基准版本”。
//! 全部只放内存，不落盘；断开或退出时清空。
//!
//! 缓存靠两件事保持正确：
//! 1. 本地端推送改动（协议 v8，见 rfs-provider 的 watch.rs）：连上后先推送整棵目录树，之后本地有改动就推送。
//!    推送生效（收到 `MirrorDone`）之后，属性和目录列表可以信任 [`long_ttl`]（默认 60 秒，`RFS_ATTR_TTL` 可调）；
//!    推送没开、出了问题、或者路径命中忽略规则（node_modules、target……）时，照旧只信任 1 秒（[`TTL`]）。
//! 2. 读文件时本地端会回报文件当前的版本，和缓存里的版本对不上就丢弃该文件的所有块。
//!
//! 推送里的属性可能比服务器自己刚写入后知道的旧（两条流的到达顺序不保证）：每条推送带着本地端当时已处理的
//! 最大写序号，某个路径最近一次修改的序号比它大，就跳过这一项（`mut_seq`）。

use lru::LruCache;
use rfs_proto::{Entry, IgnoreRules};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const BLOCK: u64 = 128 * 1024;
/// 没有推送时属性和目录列表的有效期；也是告诉内核（FUSE / WinFsp）的属性有效期。
pub const TTL: Duration = Duration::from_secs(1);
/// 默认块缓存上限（256MB）。低内存机器可用环境变量 RFS_CACHE_MB 调小，见 main.rs。
pub const DEFAULT_CAP_BYTES: usize = 256 * 1024 * 1024;

/// 有推送时属性和目录列表的有效期（默认 60 秒；环境变量 `RFS_ATTR_TTL` 指定秒数，0 = 不拉长）。
/// 推送理论上不会漏，这个期限只是兜底：万一漏了，最多这么久之后也会重新确认。
pub fn long_ttl() -> Duration {
    static T: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *T.get_or_init(|| {
        let secs = std::env::var("RFS_ATTR_TTL").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(60);
        Duration::from_secs(secs).max(TTL)
    })
}

pub fn join(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

pub fn parent_of(path: &str) -> String {
    match path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(i) => path[..i].to_string(),
    }
}

/// 推送时文件可能还在被写：修改时间离本地端当时的时间不到 2 秒（目录不算）。
/// 返回到什么时候为止不拿推送来的属性回答查询：修改时间满 2 秒以后。之后文件再被写，本地端会再推送。
fn busy_until(e: &Entry, now_ns: i64) -> Option<Instant> {
    let left = e.mtime_ns.saturating_add(rfs_proto::BUSY_NS).saturating_sub(now_ns);
    (!e.is_dir && left > 0).then(|| Instant::now() + std::time::Duration::from_nanos(left as u64))
}

fn name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or("")
}

/// 一项缓存。
struct Slot<T> {
    /// 什么时候存的（算有效期）。
    at: Instant,
    /// 推送生效时存的：可以信任 [`long_ttl`]。
    trusted: bool,
    /// 存入时的计数（[`Cache::tick`]）：请求发出之后才存进来的推送比请求的应答新，应答不能盖掉它。
    tick: u64,
    /// 来自推送时，推送带的写序号：服务器自己序号更大的修改的应答比它新，可以盖掉它；否则不能。
    nseq: Option<u64>,
    /// 推送时文件可能还在被写（`rfs_proto::BUSY_NS`）：到这个时间之前只用来防止旧应答盖掉它，不拿来回答查询。
    busy: Option<Instant>,
    v: T,
}

pub struct Cache {
    /// `None` = 已知不存在（负缓存）。
    attrs: HashMap<String, Slot<Option<Entry>>>,
    dirs: HashMap<String, Slot<Arc<BTreeMap<String, Entry>>>>,
    /// 键：(路径, 该路径的代数, 块号)。让某个文件的缓存失效只需把代数加一。
    blocks: LruCache<(String, u64, u64), Arc<Vec<u8>>>,
    block_bytes: usize,
    cap_bytes: usize,
    gens: HashMap<String, u64>,
    /// 文件的基准版本：你打开这个文件时、或我们上一次成功写入后，文件所处的版本。
    /// 写入时带给本地端做冲突检测。重连不会清掉它，这样断线期间你在本地的修改也能被发现。
    versions: HashMap<String, i64>,
    opens: HashMap<String, u32>,
    /// 推送已生效（收到了整棵目录树，且之后没有出问题）。
    watch_on: bool,
    /// 本地端的忽略规则：命中的路径没有推送，只信任 1 秒、不预读。
    ignore: IgnoreRules,
    /// 每个路径最近一次（由服务器发起的）修改的序号，用来跳过比它旧的推送。
    mut_seq: HashMap<String, u64>,
    tick: u64,
}

impl Cache {
    /// 指定块缓存的字节上限。
    pub fn with_capacity(cap_bytes: usize) -> Self {
        Self {
            attrs: HashMap::new(),
            dirs: HashMap::new(),
            blocks: LruCache::unbounded(),
            block_bytes: 0,
            cap_bytes,
            gens: HashMap::new(),
            versions: HashMap::new(),
            opens: HashMap::new(),
            watch_on: false,
            ignore: IgnoreRules::default(),
            mut_seq: HashMap::new(),
            tick: 0,
        }
    }

    /// 清空可以重新获取的缓存，推送状态复位。基准版本和打开计数保留。
    pub fn clear(&mut self) {
        self.attrs.clear();
        self.dirs.clear();
        self.blocks.clear();
        self.block_bytes = 0;
        self.gens.clear();
        self.watch_on = false;
        self.mut_seq.clear();
        self.tick += 1;
    }

    /// 发请求之前取一个计数，应答回来时带上：期间进来的推送不会被应答盖掉。
    pub fn tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    // ---- 推送 ----

    pub fn set_ignore(&mut self, rules: IgnoreRules) {
        self.ignore = rules;
    }

    pub fn ignored(&self, path: &str) -> bool {
        self.ignore.matches(path)
    }

    /// 整棵目录树已经收到：之后推送覆盖范围内的缓存可以信任更久。推送出了问题时关掉。
    pub fn set_watch_on(&mut self, on: bool) {
        self.watch_on = on;
        if !on {
            for s in self.attrs.values_mut() {
                s.trusted = false;
            }
            for s in self.dirs.values_mut() {
                s.trusted = false;
            }
        }
    }

    fn stale_notice(&self, path: &str, seq: u64) -> bool {
        self.mut_seq.get(path).is_some_and(|s| *s > seq)
    }

    /// 推送是按序号递增的：序号不超过 `seq` 的修改记录以后再也用不上，清掉（记录多了才清）。
    fn prune_mutations(&mut self, seq: u64) {
        if self.mut_seq.len() > 1024 {
            self.mut_seq.retain(|_, s| *s > seq);
        }
    }

    fn ttl_for(&self, path: &str, trusted: bool) -> Duration {
        if self.watch_on && trusted && !self.ignore.matches(path) {
            long_ttl()
        } else {
            TTL
        }
    }

    fn slot<T>(&mut self, v: T, trusted: bool, nseq: Option<u64>) -> Slot<T> {
        self.tick += 1;
        Slot { at: Instant::now(), trusted, tick: self.tick, nseq, busy: None, v }
    }

    // ---- 属性 ----

    /// 还新鲜的属性：`Some(Some(e))` 存在，`Some(None)` 已知不存在，`None` 要去问。
    pub fn attr_fresh(&self, path: &str) -> Option<Option<Entry>> {
        if let Some(s) = self.attrs.get(path) {
            if s.busy.is_some_and(|t| Instant::now() < t) {
                return None; // 推送时可能还在被写：去问本地端
            }
            if s.at.elapsed() < self.ttl_for(path, s.trusted) {
                return Some(s.v.clone());
            }
        }
        // 上一级目录的列表还新鲜、而里面没有这个名字：不存在，不用问本地端
        if path != "/" {
            let parent = parent_of(path);
            if let Some(s) = self.dirs.get(&parent) {
                if s.at.elapsed() < self.ttl_for(&parent, s.trusted) && !s.v.contains_key(name_of(path)) {
                    return Some(None);
                }
            }
        }
        None
    }

    /// 最近一次看到的属性，不管是否过期（截断时用作基准版本）。
    pub fn attr_any(&self, path: &str) -> Option<Entry> {
        self.attrs.get(path).and_then(|v| v.v.clone())
    }

    /// 只读请求（stat）的应答。`since` 是发请求前取的 [`Cache::tick`]。
    pub fn put_attr_rpc(&mut self, path: &str, e: Option<Entry>, since: u64) {
        if self.attrs.get(path).is_some_and(|s| s.tick > since) {
            return; // 请求在路上时推送来了更新的
        }
        let trusted = self.watch_on;
        self.set_attr(path, e, trusted, None);
    }

    /// 服务器自己修改（序号 `seq`）之后的结果：`Some` = 新属性，`None` = 删掉了。
    /// 上一级目录的列表跟着改，上一级目录自己的属性（修改时间变了）作废。
    pub fn put_mut(&mut self, path: &str, e: Option<Entry>, seq: u64) {
        let parent = parent_of(path);
        let e2 = e.clone();
        self.note_mutation(path, seq);
        if path != "/" {
            self.note_mutation(&parent, seq);
        }
        if self.attrs.get(path).is_some_and(|s| s.nseq.is_some_and(|n| n >= seq)) {
            return; // 推送已经带来了同时或更晚的状态
        }
        if e.is_none() {
            self.forget_subtree(path);
        }
        let trusted = self.watch_on;
        self.set_attr(path, e, trusted, None);
        if path != "/" {
            match e2 {
                Some(e) => self.dir_set(&parent, name_of(path), Some(e), None),
                None => self.dir_set(&parent, name_of(path), None, None),
            }
            // 上一级目录的修改时间变了。推送生效时本地端会把它的新属性推过来，不用为此再问一次
            // （否则每新建一个文件都多一个往返）；没有推送时作废，下次重新问。
            if !self.watch_on && !self.attrs.get(&parent).is_some_and(|s| s.nseq.is_some_and(|n| n >= seq)) {
                self.attrs.remove(&parent);
            }
        }
    }

    fn note_mutation(&mut self, path: &str, seq: u64) {
        let e = self.mut_seq.entry(path.to_string()).or_insert(0);
        *e = (*e).max(seq);
    }

    fn set_attr(&mut self, path: &str, e: Option<Entry>, trusted: bool, nseq: Option<u64>) {
        self.set_attr_busy(path, e, trusted, nseq, None);
    }

    fn set_attr_busy(&mut self, path: &str, e: Option<Entry>, trusted: bool, nseq: Option<u64>, busy: Option<Instant>) {
        let changed = match (self.attrs.get(path).map(|s| &s.v), &e) {
            (Some(Some(old)), Some(new)) => old.mtime_ns != new.mtime_ns || old.size != new.size,
            (Some(Some(_)), None) => true,
            _ => false,
        };
        if changed {
            self.invalidate_blocks(path);
        }
        let mut s = self.slot(e, trusted, nseq);
        s.busy = busy;
        self.attrs.insert(path.to_string(), s);
    }

    /// 属性作废（下次重新问），内容块一起作废。
    pub fn drop_attr(&mut self, path: &str) {
        self.invalidate_blocks(path);
        self.attrs.remove(path);
    }

    // ---- 目录 ----

    pub fn dir_fresh(&self, path: &str) -> Option<Arc<BTreeMap<String, Entry>>> {
        let s = self.dirs.get(path)?;
        (s.at.elapsed() < self.ttl_for(path, s.trusted)).then(|| s.v.clone())
    }

    /// 只读请求（列目录）的应答，同时把每个子项的属性也存起来：之后对它们的 lookup / getattr 不用再走网络。
    pub fn put_dir_rpc(&mut self, path: &str, entries: BTreeMap<String, Entry>, since: u64) -> Arc<BTreeMap<String, Entry>> {
        if self.dirs.get(path).is_some_and(|s| s.tick > since) {
            return Arc::new(entries); // 请求在路上时推送改过这个目录：应答照用，但不存
        }
        let trusted = self.watch_on;
        self.put_dir_as(path, entries, trusted, None, since)
    }

    fn put_dir_as(
        &mut self,
        path: &str,
        entries: BTreeMap<String, Entry>,
        trusted: bool,
        nseq: Option<u64>,
        since: u64,
    ) -> Arc<BTreeMap<String, Entry>> {
        self.put_dir_busy(path, entries, trusted, nseq, since, None)
    }

    /// `now_ns`：推送时本地端的时间，用来认出可能正在被写的文件（见 [`busy_until`]）。
    fn put_dir_busy(
        &mut self,
        path: &str,
        entries: BTreeMap<String, Entry>,
        trusted: bool,
        nseq: Option<u64>,
        since: u64,
        now_ns: Option<i64>,
    ) -> Arc<BTreeMap<String, Entry>> {
        // 列表里没有了的子项：忘掉（它们在本地已经被删了或改名了）
        if let Some(old) = self.dirs.get(path) {
            let gone: Vec<String> = old.v.keys().filter(|k| !entries.contains_key(*k)).map(|k| join(path, k)).collect();
            for g in gone {
                self.forget_subtree(&g);
            }
        }
        for (name, e) in &entries {
            let child = join(path, name);
            if self.attrs.get(&child).is_some_and(|s| s.tick > since) {
                continue;
            }
            let b = now_ns.and_then(|n| busy_until(e, n));
            self.set_attr_busy(&child, Some(e.clone()), trusted, nseq, b);
        }
        let arc = Arc::new(entries);
        let s = self.slot(arc.clone(), trusted, nseq);
        self.dirs.insert(path.to_string(), s);
        arc
    }

    pub fn drop_dir(&mut self, path: &str) {
        self.dirs.remove(path);
    }

    /// 目录 `parent` 的列表里加上 / 换掉（`Some`）或去掉（`None`）一项。列表没缓存就什么也不做。
    fn dir_set(&mut self, parent: &str, name: &str, e: Option<Entry>, nseq: Option<u64>) {
        self.tick += 1;
        let tick = self.tick;
        if let Some(d) = self.dirs.get_mut(parent) {
            match e {
                Some(e) => {
                    Arc::make_mut(&mut d.v).insert(name.to_string(), e);
                }
                None => {
                    if d.v.contains_key(name) {
                        Arc::make_mut(&mut d.v).remove(name);
                    }
                }
            }
            if nseq.is_some() {
                d.tick = tick;
            }
        }
    }

    /// 刚创建的空目录：直接缓存一个空列表，省掉马上就会来的 readdir。
    pub fn put_empty_dir(&mut self, path: &str) {
        let trusted = self.watch_on;
        let s = self.slot(Arc::new(BTreeMap::new()), trusted, None);
        self.dirs.insert(path.to_string(), s);
    }

    // ---- 推送来的改动 ----

    /// 推送来的整个目录列表（目录树镜像，或者本地新出现的目录）。
    pub fn apply_dir_notice(&mut self, path: &str, entries: BTreeMap<String, Entry>, seq: u64, now_ns: i64) {
        if self.stale_notice(path, seq) {
            // 服务器在这之后改过这个目录（建了 / 删了里面的东西）：整个列表不用，下次要用时重新问
            self.dirs.remove(path);
            return;
        }
        // 子项里服务器在这之后改过的那些，保留服务器自己知道的
        let mut entries = entries;
        let newer: Vec<String> = entries.keys().filter(|k| self.stale_notice(&join(path, k), seq)).cloned().collect();
        for k in newer {
            match self.attr_any(&join(path, &k)) {
                Some(e) => {
                    entries.insert(k, e);
                }
                None => {
                    entries.remove(&k);
                }
            }
        }
        let tick = self.tick;
        self.put_dir_busy(path, entries, true, Some(seq), tick, Some(now_ns));
        self.prune_mutations(seq);
    }

    /// 推送来的单项改动：`Some` = 新属性，`None` = 已经不存在。
    pub fn apply_change(&mut self, path: &str, e: Option<Entry>, seq: u64, now_ns: i64) {
        if self.stale_notice(path, seq) {
            return;
        }
        let was_dir = self.attr_any(path).map(|e| e.is_dir && e.link_target.is_none());
        let is_dir = e.as_ref().map(|e| e.is_dir && e.link_target.is_none());
        if e.is_none() || (was_dir == Some(true) && is_dir != Some(true)) {
            self.forget_subtree(path);
        }
        if path != "/" {
            self.dir_set(&parent_of(path), name_of(path), e.clone(), Some(seq));
        }
        let b = e.as_ref().and_then(|e| busy_until(e, now_ns));
        self.set_attr_busy(path, e, true, Some(seq), b);
    }

    pub fn note_notice_seq(&mut self, seq: u64) {
        self.prune_mutations(seq);
    }

    // ---- 内容块 ----

    pub fn gen(&self, path: &str) -> u64 {
        self.gens.get(path).copied().unwrap_or(0)
    }

    pub fn block(&mut self, path: &str, idx: u64) -> Option<Arc<Vec<u8>>> {
        let gen = self.gen(path);
        self.blocks.get(&(path.to_string(), gen, idx)).cloned()
    }

    pub fn has_block(&self, path: &str, idx: u64) -> bool {
        let gen = self.gen(path);
        self.blocks.contains(&(path.to_string(), gen, idx))
    }

    #[cfg(test)]
    pub fn put_block(&mut self, path: &str, idx: u64, data: Vec<u8>) {
        let gen = self.gen(path);
        self.put_block_gen(path, gen, idx, data);
    }

    /// 只有代数还是 `gen`（取的过程中文件没有作废）时才存：否则存进去的是旧内容。
    pub fn put_block_gen(&mut self, path: &str, gen: u64, idx: u64, data: Vec<u8>) -> bool {
        if self.gen(path) != gen {
            return false;
        }
        let len = data.len();
        if let Some(old) = self.blocks.put((path.to_string(), gen, idx), Arc::new(data)) {
            self.block_bytes = self.block_bytes.saturating_sub(old.len());
        }
        self.block_bytes += len;
        while self.block_bytes > self.cap_bytes {
            match self.blocks.pop_lru() {
                Some((_, v)) => self.block_bytes = self.block_bytes.saturating_sub(v.len()),
                None => {
                    self.block_bytes = 0;
                    break;
                }
            }
        }
        true
    }

    /// 让该文件已缓存的块全部作废（旧块变成不可达，等 LRU 自然淘汰）。
    pub fn invalidate_blocks(&mut self, path: &str) {
        *self.gens.entry(path.to_string()).or_insert(0) += 1;
    }

    // ---- 基准版本 ----

    pub fn version(&self, path: &str) -> Option<i64> {
        self.versions.get(path).copied()
    }

    pub fn set_version(&mut self, path: &str, v: i64) {
        self.versions.insert(path.to_string(), v);
    }

    /// 打开文件时记录计数；没有基准版本时才确立基准。
    /// 已有基准就沿用它：哪怕你在两次打开之间改过本地文件，写入时也要能发现。
    pub fn open_inc(&mut self, path: &str, mtime_ns: i64) {
        let n = self.opens.entry(path.to_string()).or_insert(0);
        *n += 1;
        self.versions.entry(path.to_string()).or_insert(mtime_ns);
    }

    /// 关闭文件只减计数。基准版本保留，直到成功写入（set_version）或删除/重命名（forget_subtree）才改变。
    pub fn open_dec(&mut self, path: &str) {
        if let Some(n) = self.opens.get_mut(path) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.opens.remove(path);
            }
        }
    }

    // ---- 删除、重命名之后 ----

    /// 忘掉这个路径以及它下面的所有东西（用于删除、重命名之后）。
    pub fn forget_subtree(&mut self, path: &str) {
        let prefix = format!("{}/", path.trim_end_matches('/'));
        let keys: Vec<String> = self
            .attrs
            .keys()
            .filter(|k| k.as_str() == path || k.starts_with(&prefix))
            .cloned()
            .collect();
        for k in &keys {
            self.invalidate_blocks(k);
            self.attrs.remove(k);
            self.versions.remove(k);
        }
        self.invalidate_blocks(path);
        self.attrs.remove(path);
        self.versions.remove(path);
        self.dirs.retain(|k, _| k.as_str() != path && !k.starts_with(&prefix));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(size: u64, mtime: i64) -> Entry {
        Entry { size, mtime_ns: mtime, is_dir: false, mode: 0o644, link_target: None }
    }
    fn d() -> Entry {
        Entry { size: 0, mtime_ns: 1, is_dir: true, mode: 0o755, link_target: None }
    }
    /// 推送时刻：远在测试里的修改时间之后（文件都不算“正在被写”）。
    const OLD: i64 = 1 << 40;

    fn age(c: &mut Cache, p: &str, secs: u64) {
        c.attrs.get_mut(p).unwrap().at -= Duration::from_secs(secs);
    }

    #[test]
    fn pushed_tree_is_trusted_longer_only_after_mirror_done_and_not_when_ignored() {
        let mut c = Cache::with_capacity(1 << 20);
        c.set_ignore(IgnoreRules::new(&["target"]));
        let mut root = BTreeMap::new();
        root.insert("a.rs".to_string(), f(1, 1));
        root.insert("target".to_string(), d());
        c.apply_dir_notice("/", root, 0, OLD);
        assert!(c.attr_fresh("/a.rs").is_some());
        // 还没收到 MirrorDone：只信任 1 秒。拿 at 往前拨来模拟时间流逝
        age(&mut c, "/a.rs", 2);
        assert!(c.attr_fresh("/a.rs").is_none());
        c.set_watch_on(true);
        assert!(c.attr_fresh("/a.rs").is_some(), "推送生效后，推送来的属性可以信任更久");
        // 忽略的目录里的东西：照旧 1 秒
        let t = c.tick();
        c.put_attr_rpc("/target/x.o", Some(f(3, 3)), t);
        age(&mut c, "/target/x.o", 2);
        assert!(c.attr_fresh("/target/x.o").is_none());
        // 不在列表里 = 不存在，不用问本地端
        assert!(matches!(c.attr_fresh("/nope.rs"), Some(None)));
        assert!(c.attr_fresh("/sub/x").is_none(), "上一级没有缓存的列表，不能下结论");
        // 推送出了问题：全部回到 1 秒
        c.set_watch_on(false);
        assert!(c.attr_fresh("/a.rs").is_none());
    }

    #[test]
    fn older_notices_do_not_undo_the_servers_own_writes() {
        let mut c = Cache::with_capacity(1 << 20);
        c.set_watch_on(true);
        c.apply_dir_notice("/", BTreeMap::new(), 0, OLD);
        // 服务器写了 /x（序号 5）
        c.put_mut("/x", Some(f(10, 50)), 5);
        assert_eq!(c.dir_fresh("/").unwrap()["x"].size, 10);
        // 序号 4 时读的推送说 /x 还是旧的：跳过
        c.apply_change("/x", Some(f(5, 40)), 4, OLD);
        assert_eq!(c.attr_any("/x").unwrap().size, 10);
        c.apply_dir_notice("/", BTreeMap::new(), 4, OLD);
        assert!(c.dir_fresh("/").is_none(), "过时的整个列表不用");
        // 序号 5 之后的推送：照用（你在本地又改了它）
        c.apply_change("/x", Some(f(7, 60)), 6, OLD);
        assert_eq!(c.attr_any("/x").unwrap().size, 7);
        // 服务器的应答（序号 6）比推送（序号 6）晚到：推送已经是同时或更晚的状态，不盖掉
        c.put_mut("/x", Some(f(10, 50)), 6);
        assert_eq!(c.attr_any("/x").unwrap().size, 7);
        // 本地删掉：负缓存
        c.apply_change("/x", None, 7, OLD);
        assert!(matches!(c.attr_fresh("/x"), Some(None)));
    }

    #[test]
    fn replies_do_not_overwrite_newer_notices() {
        let mut c = Cache::with_capacity(1 << 20);
        c.set_watch_on(true);
        let t = c.tick(); // 发出 stat
        c.apply_change("/y", Some(f(2, 2)), 1, OLD); // 请求在路上时推送来了
        c.put_attr_rpc("/y", Some(f(1, 1)), t); // 旧的应答
        assert_eq!(c.attr_any("/y").unwrap().size, 2);
        let t = c.tick();
        c.apply_change("/y", None, 2, OLD); // 本地删了
        c.put_attr_rpc("/y", Some(f(2, 2)), t);
        assert!(matches!(c.attr_fresh("/y"), Some(None)));
    }

    #[test]
    fn files_still_being_written_are_not_served_from_pushed_attributes() {
        let mut c = Cache::with_capacity(1 << 20);
        c.set_watch_on(true);
        c.apply_dir_notice("/", BTreeMap::new(), 0, OLD);
        // 推送时刚改过（还在写）：列表里有它，但属性要去问本地端
        c.apply_change("/big", Some(f(4096, OLD - 100)), 1, OLD);
        assert!(c.dir_fresh("/").unwrap().contains_key("big"));
        assert!(c.attr_fresh("/big").is_none());
        // 问回来的结果照常缓存
        let t = c.tick();
        c.put_attr_rpc("/big", Some(f(8192, OLD)), t);
        assert_eq!(c.attr_fresh("/big").unwrap().unwrap().size, 8192);
        // 早就写完的文件：直接用推送来的属性
        c.apply_change("/old", Some(f(1, 1)), 2, OLD);
        assert!(c.attr_fresh("/old").is_some());
        // 修改时间满 2 秒以后（本地端没再推送新的属性）：推送来的属性又可以用了
        c.apply_change("/soon", Some(f(7, OLD - rfs_proto::BUSY_NS + 30_000_000)), 3, OLD);
        assert!(c.attr_fresh("/soon").is_none());
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(c.attr_fresh("/soon").unwrap().unwrap().size, 7);
    }

    #[test]
    fn changed_attributes_drop_cached_blocks() {
        let mut c = Cache::with_capacity(1 << 20);
        let t = c.tick();
        c.put_attr_rpc("/f", Some(f(3, 1)), t);
        c.put_block("/f", 0, vec![1, 2, 3]);
        let g = c.gen("/f");
        c.apply_change("/f", Some(f(3, 1)), 0, OLD);
        assert!(c.has_block("/f", 0), "属性没变（自己写入的回声），块保留");
        c.apply_change("/f", Some(f(4, 2)), 0, OLD);
        assert!(!c.has_block("/f", 0));
        assert!(!c.put_block_gen("/f", g, 0, vec![9]), "作废之前开始取的块不能再存进去");
    }
}
