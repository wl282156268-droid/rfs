//! 服务器端的内存缓存：文件属性、目录列表、文件内容块、文件“基准版本”。
//! 全部只放内存，不落盘；断开或退出时清空。
//!
//! 因为还没有“本地文件变化主动推送”，缓存靠两件事保持正确：
//! 1. 属性和目录列表只信任 1 秒（TTL），过期就重新问本地端；
//! 2. 读文件时本地端会回报文件当前的版本，和缓存里的版本对不上就丢弃该文件的所有块。

use lru::LruCache;
use rfs_proto::Entry;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const BLOCK: u64 = 128 * 1024;
pub const TTL: Duration = Duration::from_secs(1);
/// 默认块缓存上限（256MB）。低内存机器可用环境变量 RFS_CACHE_MB 调小，见 main.rs。
pub const DEFAULT_CAP_BYTES: usize = 256 * 1024 * 1024;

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

pub struct Cache {
    attrs: HashMap<String, (Instant, Entry)>,
    dirs: HashMap<String, (Instant, Arc<BTreeMap<String, Entry>>)>,
    /// 键：(路径, 该路径的代数, 块号)。让某个文件的缓存失效只需把代数加一。
    blocks: LruCache<(String, u64, u64), Arc<Vec<u8>>>,
    block_bytes: usize,
    cap_bytes: usize,
    gens: HashMap<String, u64>,
    /// 文件的基准版本：你打开这个文件时、或我们上一次成功写入后，文件所处的版本。
    /// 写入时带给本地端做冲突检测。重连不会清掉它，这样断线期间你在本地的修改也能被发现。
    versions: HashMap<String, i64>,
    opens: HashMap<String, u32>,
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
        }
    }

    /// 清空可以重新获取的缓存。基准版本和打开计数保留。
    pub fn clear(&mut self) {
        self.attrs.clear();
        self.dirs.clear();
        self.blocks.clear();
        self.block_bytes = 0;
        self.gens.clear();
    }

    // ---- 属性 ----

    pub fn attr_fresh(&self, path: &str) -> Option<Entry> {
        self.attrs
            .get(path)
            .filter(|v| v.0.elapsed() < TTL)
            .map(|v| v.1.clone())
    }

    /// 最近一次看到的属性，不管是否过期（截断时用作基准版本）。
    pub fn attr_any(&self, path: &str) -> Option<Entry> {
        self.attrs.get(path).map(|v| v.1.clone())
    }

    pub fn put_attr(&mut self, path: &str, e: Entry) {
        let changed = match self.attrs.get(path) {
            Some((_, old)) => old.mtime_ns != e.mtime_ns || old.size != e.size,
            None => false,
        };
        if changed {
            self.invalidate_blocks(path);
        }
        self.attrs.insert(path.to_string(), (Instant::now(), e));
    }

    pub fn drop_attr(&mut self, path: &str) {
        self.invalidate_blocks(path);
        self.attrs.remove(path);
    }

    // ---- 目录 ----

    pub fn dir_fresh(&self, path: &str) -> Option<Arc<BTreeMap<String, Entry>>> {
        self.dirs
            .get(path)
            .filter(|v| v.0.elapsed() < TTL)
            .map(|v| v.1.clone())
    }

    /// 存入目录列表，同时把每个子项的属性也存起来：之后对它们的 lookup / getattr 不用再走网络。
    pub fn put_dir(
        &mut self,
        path: &str,
        entries: BTreeMap<String, Entry>,
    ) -> Arc<BTreeMap<String, Entry>> {
        for (name, e) in &entries {
            self.put_attr(&join(path, name), e.clone());
        }
        let arc = Arc::new(entries);
        self.dirs
            .insert(path.to_string(), (Instant::now(), arc.clone()));
        arc
    }

    pub fn drop_dir(&mut self, path: &str) {
        self.dirs.remove(path);
    }

    // ---- 内容块 ----

    pub fn block(&mut self, path: &str, idx: u64) -> Option<Arc<Vec<u8>>> {
        let gen = self.gens.get(path).copied().unwrap_or(0);
        self.blocks.get(&(path.to_string(), gen, idx)).cloned()
    }

    pub fn put_block(&mut self, path: &str, idx: u64, data: Vec<u8>) {
        let gen = self.gens.get(path).copied().unwrap_or(0);
        let len = data.len();
        if let Some(old) = self
            .blocks
            .put((path.to_string(), gen, idx), Arc::new(data))
        {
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
        self.dirs
            .retain(|k, _| k.as_str() != path && !k.starts_with(&prefix));
    }
}
