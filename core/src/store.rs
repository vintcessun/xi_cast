//! flash 上的节目目录。
//!
//! # 为什么不是一个 JSON 文件
//!
//! 上位机那份是 `data.txt`：一个 436KB 的 JSON，每次更新都
//! 「全量拉 2291 条 → 和旧的比一遍 → 整个文件重写一遍」。
//! 在电脑上无所谓，搬到 ESP32 上三条都要命：全量拉一次要几十秒、整个重写
//! 白白磨损 flash、重写到一半掉电整份数据就没了。所以这里是**只追加**的：
//! 新节目在末尾接一条，不动已经写过的东西，开机不联网也能直接播。
//!
//! # 两块区域，各用一种结构
//!
//! 存储本身交给 [`sequential_storage`]（tweedegolf 维护）：CRC、掉电恢复、
//! 磨损均衡这些嵌入式存储的基本功，以前都是在这个文件里手写的。
//!
//! ```text
//!  xicast 分区（512KB）
//!  ┌──── 状态区 32KB ────┬──────────────────── 节目区 480KB ────────────────────┐
//!  │ map：设备、进度…    │ queue：一条条节目，只追加                              │
//!  └─────────────────────┴────────────────────────────────────────────────────────┘
//! ```
//!
//! * **节目 → queue。** 节目写进去就不再改，只会往后接 —— 这就是 queue 的样子。
//!
//!   为什么不用 map：读了 sequential-storage 的源码，map 回收一页时要对页上
//!   **每一条**做一次全区查找（看它在别处有没有更新的值）。把 2300 条节目当成
//!   2300 个 key 的话，回收一页要读约 32MB flash、卡好几秒 —— 而且是用了一两个月、
//!   区域写满之后才开始出现。queue 没有这个问题：它不需要按 key 查找。
//! * **零碎状态 → map。** 设备、补齐标志、播放进度：只有几个 key，但会反复改写
//!   （进度五分钟写一次），这正是 map 擅长的：
//!   同一个 key 再写一次就是新值，旧值由库自己回收。配了 key 指针缓存，
//!   回收时不用全区扫描。
//!
//! 记录用 postcard 编码（serde 派生，没有字段名、整数变长），一条节目约 40 字节。
//!
//! # 掉电
//!
//! sequential-storage 保证任何时刻掉电都能恢复（写到一半的那条作废）。这条
//! 声明不是光信它：`sim/tests/store.rs` 用一个严格的 NOR 模拟器在写入**中途**
//! 拔电，独立验证过。
//!
//! 万一碰上库自己修不好的损坏（库 bug、flash 坏块），**开机时**整个擦掉重来
//! （见 [`Catalog::open`]）。节目表可以重新下载，而一块因为 flash 损坏永远起不来
//! 的板子，在没人值守的情况下是没人修的。
//!
//! # 一条规矩
//!
//! 这里的方法全是 async 的，而**被取消的 flash 操作会留下半截写入**（库的 README
//! 专门警告过）。所以调用方**绝不能**把这里的任何方法放进 `with_timeout`、`select`
//! 这类会中途丢弃 future 的东西里。

use embedded_storage_async::nor_flash::NorFlash;
use heapless::{String, Vec};
use sequential_storage::cache::key_pointers::ArrayKeyPointers;
use sequential_storage::cache::page_states::ArrayPageStates;
use sequential_storage::cache::{Cache, Uncached};
use sequential_storage::map::{MapConfig, MapStorage};
use sequential_storage::queue::{QueueConfig, QueueStorage};
use serde::{Deserialize, Serialize};

use crate::trace_warn;
use crate::xmtv::{Date, Item, MAX_EPISODES, SLUG_LEN, TITLE_LEN};

/// SSDP 里 USN 的最大长度。
pub const USN_LEN: usize = 96;
/// 设备描述地址的最大长度。
pub const LOCATION_LEN: usize = 128;

/// 状态区占几页（每页就是 flash 的一个擦除单位，ESP32 上是 4KB）。
///
/// 状态区和它的页状态缓存必须用同一个数：sequential-storage 的
/// `ArrayPageStates` 如果给的页数比实际少，**运行时会 panic**。
/// 所以两处都从这一个常量来，[`Catalog::open`] 里还会核对区域大小。
pub const 状态区页数: usize = 8;

/// 一条记录编码之后最多多大。
///
/// 最大的是记住的设备：USN 96 字节 + 地址 128 字节，加上长度前缀；节目最多约
/// 100 字节。sequential-storage 要求缓冲区放得下「key + value」再补齐到 4 字节，
/// 512 留足了余量。
const 记录缓冲: usize = 512;

/// 状态区里的几个 key。
mod key {
    /// 上次用的那台投屏设备
    pub const 设备: u8 = 1;
    /// 历史节目补齐了没有
    pub const 补齐: u8 = 2;
    /// 播到哪儿了：`[集的 id, 第几秒]`，id 为 0 表示没有进度
    pub const 进度: u8 = 3;
}

/// 节目区不用缓存：queue 本来就是顺着读的。
type 节目区缓存 = Cache<Uncached, Uncached, Uncached, ()>;
/// 状态区缓存页状态和 key 指针。key 只有几个，RAM 只占几十字节，
/// 换来回收时不用对每条旧记录都做一次全区查找。
type 状态区缓存 = Cache<ArrayPageStates<状态区页数>, Uncached, ArrayKeyPointers<u8, 4>, u8>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    /// 底层 flash 报错
    Flash(E),
    /// 节目区满了
    Full,
    /// 数据损坏，库的自动修复也没修好
    Corrupted,
    /// 一条记录太大放不下
    TooLarge,
    /// 区域大小不对：不是整页、太小、或者状态区和 [`状态区页数`] 对不上
    BadPartition,
    /// 库内部的逻辑错误（按理说不会出现）
    Bug,
}

impl<E> Error<E> {
    pub fn as_str(&self) -> &'static str {
        match self {
            Error::Flash(_) => "flash 读写出错",
            Error::Full => "节目区满了",
            Error::Corrupted => "flash 里的数据坏了",
            Error::TooLarge => "记录太大",
            Error::BadPartition => "分区大小不对",
            Error::Bug => "存储库内部出错",
        }
    }
}

impl<E> From<sequential_storage::Error<E>> for Error<E> {
    fn from(e: sequential_storage::Error<E>) -> Self {
        use sequential_storage::Error as S;
        match e {
            S::Storage { value, .. } => Error::Flash(value),
            S::FullStorage => Error::Full,
            S::Corrupted { .. } => Error::Corrupted,
            S::LogicBug { .. } => Error::Bug,
            S::BufferTooBig | S::BufferTooSmall(_) | S::ItemTooBig | S::SerializationError(_) => {
                Error::TooLarge
            }
            _ => Error::Bug,
        }
    }
}

/// 上次用的那台设备。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RememberedDevice {
    pub usn: String<USN_LEN>,
    pub location: String<LOCATION_LEN>,
}

/// 一集。比 [`Item`] 少一个剧目名 —— 同一部戏每集都一样，没必要存 64 份。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Episode {
    pub id: u32,
    pub publish_time: u32,
    pub date: Date,
    pub slug: [u8; SLUG_LEN],
}

impl Episode {
    /// 拼出分享页路径。
    pub fn share_path(&self) -> String<64> {
        let mut s = String::new();
        let _ = core::fmt::write(
            &mut s,
            format_args!(
                "/xmtv/{}/{}.html",
                self.date,
                core::str::from_utf8(&self.slug).unwrap_or("")
            ),
        );
        s
    }
}

/// 挑中的一部戏。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Series {
    pub title: String<TITLE_LEN>,
    /// 按播出时间从早到晚，也就是第 1 集在前
    pub episodes: Vec<Episode, MAX_EPISODES>,
}

/// 播到哪儿了。
///
/// **为什么存集的 id 而不是「第几集」**：序号不稳定。往回补历史节目时会插进来
/// 比现有都老的几集，而 [`Series::episodes`] 是按播出时间排的，同一集的下标第二天
/// 就变了。id 是上游给的，不会变。
///
/// **为什么不连剧目名一起存**：用 id 反查就有（[`Catalog::title_of`]），而且要播
/// 这一集本来就得从节目表里读它的分享页地址 —— 那条节目要是不在了，存了剧目名
/// 也播不了。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub episode_id: u32,
    /// 这一集播到第几秒。这个数来自**电视自己报的位置**，不是我们数的 ——
    /// 有人拿遥控器拖过进度条的话，该跟着电视走
    pub 位置秒: u32,
}

/// 开机时扫一遍得到的全部情况，之后增量维护。
#[derive(Debug, Clone, Default)]
pub struct Summary {
    /// 有多少条节目
    pub items: u32,
    /// 最新一条的发布时间（增量更新的水位）
    pub newest: u32,
    /// 最老一条的发布时间（往回补历史节目时用）
    pub oldest: u32,
    /// 历史节目补齐了没
    pub backfilled: bool,
    /// 上次记住的设备
    pub device: Option<RememberedDevice>,
    /// 上次播到哪儿了
    pub progress: Option<Progress>,
}

impl Summary {
    fn 记一条(&mut self, publish_time: u32) {
        self.items += 1;
        self.newest = self.newest.max(publish_time);
        self.oldest = if self.oldest == 0 {
            publish_time
        } else {
            self.oldest.min(publish_time)
        };
    }
}

/// flash 上的目录。
///
/// `F` 是一块异步 NOR flash。节目区和状态区是两块**独立**的区域 —— 板子上是
/// 同一块物理 flash 用 `embassy_embedded_hal::flash::partition::Partition`
/// 切出来的两段，模拟器里是两个假 flash。
pub struct Catalog<F: NorFlash> {
    节目: QueueStorage<F, 节目区缓存>,
    状态: MapStorage<u8, F, 状态区缓存>,
    summary: Summary,
    /// 给库用的临时缓冲区
    buf: [u8; 记录缓冲],
    /// postcard 编码的输出（和 `buf` 分开：写 map 时两者要同时用）
    编码: [u8; 记录缓冲],
}

impl<F: NorFlash> Catalog<F> {
    /// 打开目录，扫一遍拿到 [`Summary`]。
    ///
    /// **库报告数据损坏、自动修复也没修好时，整个擦掉重来**。这是全仓库唯一一处
    /// 会主动擦数据的地方，只在开机时发生：运行中碰到损坏的话，app 那边会复位，
    /// 让下一次开机走到这里来处理。擦的时候用 [`Self::release`] 把 flash 拆回来
    /// 直接按页擦，**不走库的 `erase_all`** —— 那是在同一个已经坏掉的状态上操作的。
    pub async fn open(节目区: F, 状态区: F) -> Result<Self, Error<F::Error>> {
        let mut me = Self::装上(节目区, 状态区)?;
        match me.rescan().await {
            Ok(()) => return Ok(me),
            Err(Error::Corrupted | Error::Bug) => {}
            Err(e) => return Err(e),
        }

        trace_warn!("flash 里的数据坏了，库自己也没修好。整个擦掉重来，节目表会重新下载");
        let (mut 节目区, mut 状态区) = me.release();
        擦掉(&mut 节目区).await?;
        擦掉(&mut 状态区).await?;
        let mut me = Self::装上(节目区, 状态区)?;
        me.rescan().await?;
        Ok(me)
    }

    fn 装上(节目区: F, 状态区: F) -> Result<Self, Error<F::Error>> {
        let 页 = F::ERASE_SIZE;
        let (节目区大小, 状态区大小) = (节目区.capacity(), 状态区.capacity());
        if 状态区大小 != 状态区页数 * 页 {
            return Err(Error::BadPartition);
        }
        if 节目区大小 < 2 * 页 || !节目区大小.is_multiple_of(页) {
            return Err(Error::BadPartition);
        }
        Ok(Self {
            节目: QueueStorage::new(
                节目区,
                QueueConfig::new(0..节目区大小 as u32),
                Cache::new_uncached(),
            ),
            状态: MapStorage::new(
                状态区,
                MapConfig::new(0..状态区大小 as u32),
                Cache::new(ArrayPageStates::new(), Uncached, ArrayKeyPointers::new()),
            ),
            summary: Summary::default(),
            buf: [0; 记录缓冲],
            编码: [0; 记录缓冲],
        })
    }

    /// 从头扫一遍，重建 [`Summary`]。
    async fn rescan(&mut self) -> Result<(), Error<F::Error>> {
        let mut s = Summary::default();
        {
            let Self { 节目, buf, .. } = self;
            let mut it = 节目.iter().await?;
            while let Some(entry) = it.next(&mut buf[..]).await? {
                // 解不开的记录（按理不会有：写进去的都是我们编的）跳过就好
                if let Ok(item) = postcard::from_bytes::<Item>(&entry) {
                    s.记一条(item.publish_time);
                }
            }
        }
        s.device = self.读设备().await?;
        s.progress = self
            .状态
            .fetch_item::<[u32; 2]>(&mut self.buf, &key::进度)
            .await?
            .and_then(|[id, 秒]| {
                (id != 0).then_some(Progress {
                    episode_id: id,
                    位置秒: 秒,
                })
            });
        s.backfilled = self
            .状态
            .fetch_item::<bool>(&mut self.buf, &key::补齐)
            .await?
            .unwrap_or(false);
        self.summary = s;
        Ok(())
    }

    async fn 读设备(&mut self) -> Result<Option<RememberedDevice>, Error<F::Error>> {
        let Some(bytes) = self
            .状态
            .fetch_item::<&[u8]>(&mut self.buf, &key::设备)
            .await?
        else {
            return Ok(None);
        };
        Ok(postcard::from_bytes(bytes).ok())
    }

    pub fn summary(&self) -> &Summary {
        &self.summary
    }

    /// 节目区还剩多少字节能写。
    pub async fn 节目区剩余(&mut self) -> Result<u32, Error<F::Error>> {
        Ok(self.节目.space_left().await?)
    }

    /// 追加一条节目。
    ///
    /// 节目区满了**不覆盖**，而是报错。queue 满了只能丢「最老的一页」，可我们
    /// 补历史是倒着插的（先存最新的，再往回补老的），最老的那页里装的其实是
    /// **最新**的节目 —— 覆盖等于把刚更新的节目扔掉。实际上也碰不到：节目表约
    /// 150KB，节目区 480KB，按一天一条要几十年才写满。
    pub async fn append_item(&mut self, item: &Item) -> Result<(), Error<F::Error>> {
        let n = postcard::to_slice(item, &mut self.编码)
            .map_err(|_| Error::TooLarge)?
            .len();
        if let Err(e) = self.节目.push(&self.编码[..n], false).await {
            let e = Error::from(e);
            if matches!(e, Error::Full) {
                trace_warn!("节目区满了，新节目写不进去（按理几十年都碰不到，碰到了得查一下）");
            }
            return Err(e);
        }
        self.summary.记一条(item.publish_time);
        Ok(())
    }

    /// 记住这次用的设备，下次开机直接找它，省掉一轮 SSDP 扫描。
    pub async fn remember_device(
        &mut self,
        usn: &str,
        location: &str,
    ) -> Result<(), Error<F::Error>> {
        if self
            .summary
            .device
            .as_ref()
            .is_some_and(|d| d.usn == usn && d.location == location)
        {
            // 和上次一模一样就不写：每次开机都写一条的话，白白多回收几次
            return Ok(());
        }
        let device = RememberedDevice {
            usn: String::try_from(usn).map_err(|_| Error::TooLarge)?,
            location: String::try_from(location).map_err(|_| Error::TooLarge)?,
        };
        let n = postcard::to_slice(&device, &mut self.编码)
            .map_err(|_| Error::TooLarge)?
            .len();
        self.状态
            .store_item(&mut self.buf, &key::设备, &&self.编码[..n])
            .await?;
        self.summary.device = Some(device);
        Ok(())
    }

    /// 记下播到哪儿了。
    ///
    /// 和上次一模一样就不写：电视暂停着不动的时候位置一直是同一个数，
    /// 不去重的话会一直写，白白多回收几次。
    pub async fn save_progress(
        &mut self,
        episode_id: u32,
        位置秒: u32,
    ) -> Result<(), Error<F::Error>> {
        let 新的 = Progress {
            episode_id, 位置秒
        };
        if self.summary.progress == Some(新的) {
            return Ok(());
        }
        self.状态
            .store_item(&mut self.buf, &key::进度, &[episode_id, 位置秒])
            .await?;
        self.summary.progress = Some(新的);
        Ok(())
    }

    /// 清掉进度（下次开机随机挑一部）。用 id 为 0 表示「没有」：
    /// 删除一个 key 要求 flash 支持重复写同一个字，写个 0 就不用。
    pub async fn clear_progress(&mut self) -> Result<(), Error<F::Error>> {
        if self.summary.progress.is_none() {
            return Ok(());
        }
        self.状态
            .store_item(&mut self.buf, &key::进度, &[0u32, 0])
            .await?;
        self.summary.progress = None;
        Ok(())
    }

    /// 某一集属于哪部戏。开机续播时拿存下来的集 id 反查剧目名。
    pub async fn title_of(
        &mut self,
        episode_id: u32,
    ) -> Result<Option<String<TITLE_LEN>>, Error<F::Error>> {
        let mut found = None;
        self.for_each_item(|item| {
            if item.id == episode_id {
                found = Some(item.title.clone());
                return false;
            }
            true
        })
        .await?;
        Ok(found)
    }

    /// 标记历史节目已经补齐（以后开机就只查当天新增的了）。
    pub async fn mark_backfilled(&mut self) -> Result<(), Error<F::Error>> {
        if self.summary.backfilled {
            return Ok(());
        }
        self.状态
            .store_item(&mut self.buf, &key::补齐, &true)
            .await?;
        self.summary.backfilled = true;
        Ok(())
    }

    /// 随机挑一部戏，把它的所有集收齐。
    ///
    /// 不在 RAM 里建索引：顺着读两遍节目区。第一遍找到第 `seed % 条数` 条，
    /// 记下它的剧目名；第二遍把同名的都收上来。2300 条读两遍是几十毫秒的事，
    /// 换来的是内存占用跟节目条数无关。
    pub async fn pick_series(&mut self, seed: u32) -> Result<Option<Series>, Error<F::Error>> {
        if self.summary.items == 0 {
            return Ok(None);
        }
        let target = seed % self.summary.items;

        let mut seen = 0u32;
        let mut title: Option<String<TITLE_LEN>> = None;
        self.for_each_item(|item| {
            if seen == target {
                title = Some(item.title.clone());
                return false;
            }
            seen += 1;
            true
        })
        .await?;
        match title {
            Some(title) => self.series_by_title(&title).await,
            None => Ok(None),
        }
    }

    /// 按剧目名把一部戏的所有集收上来，按播出时间排好。找不到就是 `None`。
    pub async fn series_by_title(
        &mut self,
        title: &str,
    ) -> Result<Option<Series>, Error<F::Error>> {
        let Ok(title) = String::<TITLE_LEN>::try_from(title) else {
            return Ok(None);
        };

        let mut episodes: Vec<Episode, MAX_EPISODES> = Vec::new();
        let mut 放不下 = 0u32;
        self.for_each_item(|item| {
            // 同一条被写进去两次（比如更新时判重没拦住）只算一次
            if item.title == title && !episodes.iter().any(|e| e.id == item.id) {
                let episode = Episode {
                    id: item.id,
                    publish_time: item.publish_time,
                    date: item.date,
                    slug: item.slug,
                };
                if episodes.push(episode).is_err() {
                    放不下 += 1;
                }
            }
            true
        })
        .await?;

        if 放不下 > 0 {
            // 固定容量，满了只能扔。但要说出来：多出来的那几集永远播不到
            trace_warn!(
                "《{}》有 {} 集，超过上限 {}，多出来的 {} 集播不到",
                title.as_str(),
                MAX_EPISODES as u32 + 放不下,
                MAX_EPISODES,
                放不下
            );
        }
        if episodes.is_empty() {
            return Ok(None);
        }
        // 节目区里的顺序是「先存最新的、再往回补老的、再追加当天的」，
        // 本来就不是按时间排的，必须自己排
        episodes.sort_unstable_by_key(|e| e.publish_time);
        Ok(Some(Series { title, episodes }))
    }

    /// 从老到新过一遍所有节目。`f` 返回 `false` 就提前停下。
    pub async fn for_each_item(
        &mut self,
        mut f: impl FnMut(&Item) -> bool,
    ) -> Result<(), Error<F::Error>> {
        let Self { 节目, buf, .. } = self;
        let mut it = 节目.iter().await?;
        while let Some(entry) = it.next(&mut buf[..]).await? {
            if let Ok(item) = postcard::from_bytes::<Item>(&entry)
                && !f(&item)
            {
                break;
            }
        }
        Ok(())
    }

    /// 把两块 flash 拆回来（测试里用来模拟重启）。
    pub fn release(self) -> (F, F) {
        let (节目区, _) = self.节目.destroy();
        let (状态区, _) = self.状态.destroy();
        (节目区, 状态区)
    }
}

/// 把一整块区域擦成全 0xFF。
async fn 擦掉<F: NorFlash>(flash: &mut F) -> Result<(), Error<F::Error>> {
    let 大小 = flash.capacity() as u32;
    flash.erase(0, 大小).await.map_err(Error::Flash)
}
