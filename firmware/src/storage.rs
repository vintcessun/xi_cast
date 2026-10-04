//! 从分区表里找到存节目的那块 flash。
//!
//! # 为什么不写死一个地址
//!
//! 写死偏移量的话，哪天固件变大越过了那个地址，就会**静默地**把自己的代码
//! 当成节目数据覆盖掉。分区表是 ESP-IDF 引导器本来就要读的东西，
//! 按名字找过去既安全又能在改布局时自动跟上。
//!
//! # ESP32-S3 的 cache 问题
//!
//! 这块是最容易在真机上翻车、而在电脑上永远测不出来的地方，说清楚：
//!
//! 代码是**从 flash 上直接执行**的（XIP，靠指令 cache 加速）。而写 flash
//! 的时候，cache 必须先关掉 —— 关掉的那一小段时间里，任何「从 flash 取指令
//! 或取数据」的行为都会当场炸掉。esp-storage 的处理办法是把写操作那几十行
//! 放进 IRAM（片上 RAM）、并且关中断，所以**写 flash 的那个核**是安全的。
//!
//! 但另一个核不安全。ESP32-S3 是双核，如果第二个核正在跑（而且正从 flash
//! 取指令），一次 flash 写就能让它跑飞。esp-storage 默认的策略是
//! [`MultiCoreStrategy::Error`]：发现另一个核在跑就**直接让写失败**，
//! 而不是赌一把。
//!
//! 这个固件的做法是**根本不启用第二个核**：esp-rtos 只跑在核 0 上，
//! 所有任务（WiFi、网络栈、投屏）都是一个 executor 上的 async 任务。
//! 于是默认策略就是对的，一次 flash 写既不会失败也不会伤到谁。
//!
//! 还有两个配套的讲究：
//!
//! * **写要小块、要短。** cache 关着的时候 WiFi 收不了包。所以目录是
//!   「一条记录一次写」（几十字节），而不是攒一大批一起写。
//! * **开机时的检查和兜底擦除放在联网之前做。** 万一 flash 坏到要整个擦掉
//!   （见 `Catalog::open`），擦 512KB 是 128 个扇区，累计好几秒 cache 是关着的；
//!   这时候还没连 WiFi，没有连接会因此断掉。
//!
//! # 一块 flash 切成两段
//!
//! 目录要两块独立的区域（节目区一个 queue、状态区一个 map，见 `core::store`）。
//! 物理上是同一块 flash，用 embassy-embedded-hal 的 `Partition` 切开，
//! 两段共用一个互斥锁 —— 都是官方组件，不需要自己写适配层。
//!
//! [`MultiCoreStrategy::Error`]: https://docs.rs/esp-storage

use embassy_embedded_hal::adapter::{BlockingAsync, YieldingAsync};
use embassy_embedded_hal::flash::partition::Partition;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use esp_bootloader_esp_idf::partitions::{
    self, PARTITION_TABLE_MAX_LEN, PartitionEntry, PartitionTable,
};
use esp_storage::FlashStorage;
use xi_cast_core::store;

use crate::mk_static;

/// 分区表里那块数据分区叫什么（见 `firmware/partitions.csv`）。
pub const PARTITION_LABEL: &str = "xicast";

/// 包好的整块 flash。一层一层是这么来的，每层都是官方组件、各有用处：
///
/// * `FlashStorage`：esp-storage 的**同步** flash；
/// * `BlockingAsync`：同步转异步 —— sequential-storage 只认异步接口；
/// * `YieldingAsync`：每次 flash 操作之后让出一下 CPU。擦写本身在硬件上就是
///   阻塞的（代码从 flash 直接执行，擦写时 cache 必须关着），变不成真正的非阻塞；
///   能做的只是在两次操作之间让 WiFi 和网络栈插进来跑一下。
type 整块 = YieldingAsync<BlockingAsync<&'static mut FlashStorage<'static>>>;

/// 目录用的一段区域（节目区或状态区）。
pub type CatalogFlash = Partition<'static, CriticalSectionRawMutex, 整块>;

#[derive(Debug)]
pub enum Error {
    /// 分区表读不出来（没按 `partitions.csv` 烧过？）
    TableUnreadable,
    /// 分区表里没有叫 `xicast` 的分区
    NotFound,
    /// 分区太小，放不下状态区再加两页节目区
    TooSmall,
}

/// 按名字找到数据分区，切成 `(节目区, 状态区)` 两段。
///
/// 状态区在前、大小固定（`store::状态区页数` 页），剩下的全给节目区。
pub fn open(
    flash: &'static mut FlashStorage<'static>,
    table_buf: &'static mut [u8; PARTITION_TABLE_MAX_LEN],
) -> Result<(CatalogFlash, CatalogFlash), Error> {
    // 先借用着 flash 读分区表，把偏移和长度抄出来；之后 flash 整个交给适配器
    let (偏移, 长度) = {
        let table: PartitionTable<'static> =
            partitions::read_partition_table(&mut *flash, table_buf)
                .map_err(|_| Error::TableUnreadable)?;
        let entry: PartitionEntry<'static> = table
            .iter()
            .find(|e| e.label_as_str() == PARTITION_LABEL)
            .ok_or(Error::NotFound)?;
        (entry.offset(), entry.len())
    };

    let 页 = FlashStorage::SECTOR_SIZE;
    let 状态区大小 = store::状态区页数 as u32 * 页;
    if 长度 < 状态区大小 + 2 * 页 {
        return Err(Error::TooSmall);
    }
    log::info!(
        "找到数据分区 {PARTITION_LABEL}：偏移 {偏移:#x}，大小 {长度} 字节          （状态区 {状态区大小} + 节目区 {}）",
        长度 - 状态区大小
    );

    let 共享 = mk_static!(
        Mutex<CriticalSectionRawMutex, 整块>,
        Mutex::new(YieldingAsync::new(BlockingAsync::new(flash)))
    );
    let 状态区 = Partition::new(共享, 偏移, 状态区大小);
    let 节目区 = Partition::new(共享, 偏移 + 状态区大小, 长度 - 状态区大小);
    Ok((节目区, 状态区))
}
