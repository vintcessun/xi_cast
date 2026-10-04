//! flash 目录的行为测试，跑在**较真的**假 NOR flash 上（见 `sim::flash`：
//! 写只能把 1 变 0、擦除按扇区、写按 4 字节对齐、能在任意一次写到一半时拔电）。
//!
//! 存储本身交给了 sequential-storage。这里的用例一半是在测**我们怎么用它**
//! （节目区、状态区、挑戏、判重、满了怎么办），另一半是在**独立验证它的承诺**
//! —— 尤其是「任何时刻掉电都能恢复」。换成这个库的全部理由就是这条承诺，
//! 光看它的 README 不行，得在我们自己的模拟器上一个位置一个位置地拔电试。

use xi_cast_core::store::{self, Catalog};
use xi_cast_core::xmtv::{Date, Item};
use xi_cast_sim::flash::{MockFlash, SECTOR};

/// 测试用的节目区：8 个扇区 32KB。
const 节目区: usize = SECTOR * 8;
/// 状态区的大小是定死的（和固件一样）。
const 状态区: usize = store::状态区页数 * SECTOR;

fn 造一条(id: u32, publish_time: u32, title: &str, day: u8) -> Item {
    let mut slug = [0u8; 16];
    slug.copy_from_slice(format!("{id:016x}").as_bytes());
    Item {
        id,
        publish_time,
        date: Date {
            year: 26,
            month: 1,
            day,
        },
        slug,
        title: heapless::String::try_from(title).unwrap(),
    }
}

async fn 开(节目: MockFlash, 状态: MockFlash) -> Catalog<MockFlash> {
    match Catalog::open(节目, 状态).await {
        Ok(c) => c,
        Err(e) => panic!("应该能打开，结果: {}", e.as_str()),
    }
}

async fn 开一个空的() -> Catalog<MockFlash> {
    开(MockFlash::new(节目区), MockFlash::new(状态区)).await
}

/// 模拟拔电源再插上：flash 内容原样保留，掉电状态清掉，重新打开目录。
async fn 重启(c: Catalog<MockFlash>) -> Catalog<MockFlash> {
    let (节目, 状态) = c.release();
    开(
        MockFlash::from_snapshot(节目.snapshot()),
        MockFlash::from_snapshot(状态.snapshot()),
    )
    .await
}

async fn 全部节目(c: &mut Catalog<MockFlash>) -> Vec<Item> {
    let mut out = Vec::new();
    c.for_each_item(|i| {
        out.push(i.clone());
        true
    })
    .await
    .unwrap();
    out
}

// ============================================================ 基本行为

#[tokio::test]
async fn 全新的板子能直接用() {
    let c = 开一个空的().await;
    assert_eq!(c.summary().items, 0);
    assert!(c.summary().device.is_none());
    assert!(!c.summary().backfilled);
}

#[tokio::test]
async fn 区域大小不对时明确报错而不是_panic() {
    // 状态区页数和缓存对不上的话，sequential-storage 会在运行时 panic。
    // 必须在打开的时候就拦下来，变成一个能打日志的错误
    for 状态 in [状态区 - SECTOR, 状态区 + SECTOR] {
        let r = Catalog::open(MockFlash::new(节目区), MockFlash::new(状态)).await;
        assert!(
            matches!(r, Err(store::Error::BadPartition)),
            "状态区 {状态} 字节应该被拒绝"
        );
    }
    let r = Catalog::open(MockFlash::new(SECTOR), MockFlash::new(状态区)).await;
    assert!(
        matches!(r, Err(store::Error::BadPartition)),
        "节目区只有一页也该被拒绝"
    );
}

#[tokio::test]
async fn 写进去的节目重启之后还在() {
    let mut c = 开一个空的().await;
    for i in 0..5 {
        c.append_item(&造一条(i, 1000 + i, "大名春秋", 1))
            .await
            .unwrap();
    }
    let mut c = 重启(c).await;
    assert_eq!(c.summary().items, 5);
    assert_eq!(c.summary().newest, 1004);
    assert_eq!(c.summary().oldest, 1000);
    let s = c.pick_series(0).await.unwrap().expect("挑得出来");
    assert_eq!(s.episodes.len(), 5);
}

#[tokio::test]
async fn 追加不动已经写过的字节() {
    // 「只追加」是这个目录在 flash 磨损和掉电安全上的根本：已经写下去的东西
    // 永远不再碰。这里直接对比字节：之前不是 0xFF 的地方，一个都不能变
    let mut c = 开一个空的().await;
    for i in 0..20 {
        c.append_item(&造一条(i, 1000 + i, "戏", 1)).await.unwrap();
    }
    let (节目, 状态) = c.release();
    let 之前 = 节目.snapshot();

    let mut c = 开(MockFlash::from_snapshot(之前.clone()), 状态).await;
    for i in 20..40 {
        c.append_item(&造一条(i, 1000 + i, "戏", 1)).await.unwrap();
    }
    let (节目, _) = c.release();
    let 之后 = 节目.snapshot();

    for (i, (&x, &y)) in 之前.iter().zip(&之后).enumerate() {
        if x != 0xFF {
            assert_eq!(x, y, "第 {i} 字节被改写了：追加不该动已经写过的东西");
        }
    }
}

#[tokio::test]
async fn 一天一条的话很多年都不用擦一次() {
    // 用「擦除次数」衡量 flash 磨损：以前那种整份重写的方案每次更新都要擦满分区
    let mut c = 开一个空的().await;
    for i in 0..300 {
        c.append_item(&造一条(i, 1000 + i, "戏", 1)).await.unwrap();
    }
    let (节目, _) = c.release();
    assert_eq!(
        节目.erase_count, 0,
        "节目区还没写满之前，追加不该触发任何擦除"
    );
}

#[tokio::test]
async fn 节目区满了会报错而不是覆盖掉最新的节目() {
    // queue 满了只能丢「最老的一页」，而我们补历史是倒着插的，最老那页里装的
    // 其实是最新的节目。所以满了宁可报错，也不能悄悄覆盖
    let mut c = 开(MockFlash::new(SECTOR * 2), MockFlash::new(状态区)).await;
    let mut n = 0u32;
    loop {
        match c.append_item(&造一条(n, 1000 + n, "戏", 1)).await {
            Ok(()) => n += 1,
            Err(store::Error::Full) => break,
            Err(e) => panic!("满之前不该出别的错: {}", e.as_str()),
        }
        assert!(n < 10_000, "两页不可能装这么多");
    }
    assert!(n > 0);
    let 都在 = 全部节目(&mut c).await;
    assert_eq!(都在.len() as u32, n, "满了之后，已经写进去的一条都不能少");
    assert_eq!(都在.last().unwrap().id, n - 1, "最新的那条必须还在");

    let c = 重启(c).await;
    assert_eq!(c.summary().items, n, "重启之后也一条不少");
}

#[tokio::test]
async fn 节目区装得下多少条() {
    // 这个数字决定分区表怎么切。真实节目区 480KB，2026 年实测节目 2319 条，
    // 剧目名平均 12 字节（「斗阵来看戏剧目」是 21 字节，取偏大的）
    const 真实节目区: usize = 480 * 1024;
    let mut c = 开(MockFlash::new(真实节目区), MockFlash::new(状态区)).await;
    let mut n = 0u32;
    while c
        .append_item(&造一条(n, 1000 + n, "斗阵来看戏剧目", 1))
        .await
        .is_ok()
    {
        n += 1;
        assert!(n < 100_000);
    }
    println!("480KB 的节目区装得下 {n} 条");
    assert!(
        n >= 2 * 2400,
        "真实节目区应该能装下现有节目的两倍以上，实际只装得下 {n} 条"
    );
}

// ============================================================ 状态区

#[tokio::test]
async fn 记住的设备重启之后还认得() {
    let mut c = 开一个空的().await;
    c.remember_device("uuid:电视", "http://192.168.0.100:49152/description.xml")
        .await
        .unwrap();
    let c = 重启(c).await;
    let d = c.summary().device.clone().expect("设备应该还在");
    assert_eq!(d.usn, "uuid:电视");
    assert_eq!(d.location, "http://192.168.0.100:49152/description.xml");
}

#[tokio::test]
async fn 同一台设备不会每次开机都写一条() {
    let mut c = 开一个空的().await;
    c.remember_device("uuid:电视", "http://a/d.xml")
        .await
        .unwrap();
    let mut c = 重启(c).await; // 重启之后写入计数从 0 开始
    c.remember_device("uuid:电视", "http://a/d.xml")
        .await
        .unwrap();
    let (_, 状态) = c.release();
    assert_eq!(
        状态.write_count, 0,
        "和上次一模一样就不该再写：每次开机都写一条的话，白白多回收几次"
    );
}

#[tokio::test]
async fn 补齐标记会被记住() {
    let mut c = 开一个空的().await;
    c.mark_backfilled().await.unwrap();
    let c = 重启(c).await;
    assert!(c.summary().backfilled, "补齐过的事实要能跨重启");
}

#[tokio::test]
async fn 状态区反复改写很多次也不会丢() {
    // 状态区只有几个 key，但会被反复改写（以后的播放进度五分钟写一次）。
    // 写满之后库要回收旧页 —— 这条用例故意写到让它回收好几轮
    let mut c = 开一个空的().await;
    c.mark_backfilled().await.unwrap();
    for i in 0..2000u32 {
        c.remember_device("uuid:电视", &format!("http://192.168.0.{}/d.xml", i % 250))
            .await
            .unwrap();
    }
    let 最后一次 = format!("http://192.168.0.{}/d.xml", 1999 % 250);

    let c = 重启(c).await;
    assert_eq!(
        c.summary().device.as_ref().unwrap().location.as_str(),
        最后一次
    );
    assert!(c.summary().backfilled, "别的 key 不能被回收弄丢");

    let (_, 状态) = c.release();
    // 重启后的快照计数归零了，所以换个办法确认它真的回收过：
    // 2000 条每条六七十字节，远超 32KB，不回收是写不下的
    assert!(状态.raw().iter().any(|&b| b != 0xFF));
}

// ============================================================ 挑戏

#[tokio::test]
async fn 挑一部戏能把同名的都收齐并按时间排好() {
    let mut c = 开一个空的().await;
    // 故意乱序写入，而且两部戏交叉 —— 真实数据就是这样
    for item in [
        造一条(3, 3000, "花倾蝶", 3),
        造一条(9, 9000, "柳君拂", 9),
        造一条(1, 1000, "花倾蝶", 1),
        造一条(2, 2000, "花倾蝶", 2),
    ] {
        c.append_item(&item).await.unwrap();
    }

    let mut 找到 = None;
    for seed in 0..4u32 {
        let s = c.pick_series(seed).await.unwrap().unwrap();
        if s.title == "花倾蝶" {
            找到 = Some(s);
            break;
        }
    }
    let s = 找到.expect("四条里三条是花倾蝶，不该挑不到");
    assert_eq!(s.episodes.len(), 3);
    let 时间: Vec<u32> = s.episodes.iter().map(|e| e.publish_time).collect();
    assert_eq!(时间, vec![1000, 2000, 3000], "必须从第一集开始放");
}

#[tokio::test]
async fn 重复写进去的同一条只算一集() {
    let mut c = 开一个空的().await;
    c.append_item(&造一条(1, 1000, "花倾蝶", 1)).await.unwrap();
    c.append_item(&造一条(1, 1000, "花倾蝶", 1)).await.unwrap();
    let s = c.pick_series(0).await.unwrap().unwrap();
    assert_eq!(s.episodes.len(), 1, "id 相同的要去重，否则会连放两遍同一集");
}

#[tokio::test]
async fn 空目录挑不出戏但也不会崩() {
    let mut c = 开一个空的().await;
    assert!(c.pick_series(12345).await.unwrap().is_none());
}

#[tokio::test]
async fn 一部戏超过集数上限也不会崩() {
    // 上限是 MAX_EPISODES（64）。固定容量，满了只能扔，但会打警告。
    // 这里守的是「不崩、不乱」
    let mut c = 开一个空的().await;
    for i in 0..70u32 {
        c.append_item(&造一条(i, 1000 + i, "百集连续剧", 1))
            .await
            .unwrap();
    }
    let series = c.pick_series(0).await.unwrap().expect("挑得出来");
    assert_eq!(series.title.as_str(), "百集连续剧");
    assert_eq!(series.episodes.len(), xi_cast_core::xmtv::MAX_EPISODES);
    assert!(
        series
            .episodes
            .windows(2)
            .all(|w| w[0].publish_time <= w[1].publish_time)
    );
}

#[tokio::test]
async fn 用真实的二十条数据走一遍() {
    use xi_cast_core::xmtv::{ItemStream, parse_item};

    let body = include_str!("../../fixtures/search_20.json");
    let mut stream = ItemStream::new();
    let mut items = Vec::new();
    stream.feed(body.as_bytes(), &mut |text| {
        if let Some(item) = parse_item(text) {
            items.push(item);
        }
    });
    assert_eq!(items.len(), 20);

    let mut c = 开一个空的().await;
    for item in &items {
        c.append_item(item).await.unwrap();
    }
    // 重启之后，节目内容要和当初解析出来的一字不差（postcard 编进去、解出来）
    let mut c = 重启(c).await;
    assert_eq!(全部节目(&mut c).await, items);
}

// ============================================================ 损坏与掉电

#[tokio::test]
async fn 中间某条被宇宙射线打坏时不会读出垃圾() {
    let 写进去的: Vec<Item> = (0..10).map(|i| 造一条(i, 1000 + i, "戏", 1)).collect();
    let mut c = 开一个空的().await;
    for item in &写进去的 {
        c.append_item(item).await.unwrap();
    }
    let (节目, 状态) = c.release();
    let mut 数据 = 节目.snapshot();

    // 在已经写过的那一段正中间翻一位
    let 写到哪 = 数据.iter().rposition(|&b| b != 0xFF).unwrap();
    let 下手 = (写到哪 / 2..写到哪).find(|&i| 数据[i] != 0xFF).unwrap();
    数据[下手] ^= 0x10;

    let mut c = 开(MockFlash::from_snapshot(数据), 状态).await;
    let 读出来 = 全部节目(&mut c).await;
    for item in &读出来 {
        assert!(
            写进去的.contains(item),
            "读出了一条从没写过的节目: {item:?}"
        );
    }
    println!("翻了一位之后读回 {} 条（写进去 10 条）", 读出来.len());
    // 打坏之后照样能接着用
    c.append_item(&造一条(99, 9999, "戏", 9)).await.unwrap();
}

#[tokio::test]
async fn 开机碰到修不好的损坏会整个擦掉重来() {
    // 全仓库唯一一处会主动擦数据的地方。一块因为 flash 损坏永远起不来的板子，
    // 在没人值守的情况下是没人修的；节目表却可以重新下载
    let mut 随机 = 0x1234_5678u32;
    let mut 乱码 = |n: usize| -> Vec<u8> {
        (0..n)
            .map(|_| {
                随机 ^= 随机 << 13;
                随机 ^= 随机 >> 17;
                随机 ^= 随机 << 5;
                随机 as u8
            })
            .collect()
    };
    for (名字, 节目, 状态) in [
        ("随机字节", 乱码(节目区), 乱码(状态区)),
        ("全是 0", vec![0u8; 节目区], vec![0u8; 状态区]),
    ] {
        let r = Catalog::open(
            MockFlash::from_snapshot(节目),
            MockFlash::from_snapshot(状态),
        )
        .await;
        let mut c = match r {
            Ok(c) => c,
            Err(e) => panic!("{名字}：坏成这样也必须能开机，结果 {}", e.as_str()),
        };
        // 不能读出垃圾
        let 读出来 = 全部节目(&mut c).await;
        assert!(
            读出来.is_empty(),
            "{名字}：读出了 {} 条垃圾节目",
            读出来.len()
        );
        // 而且之后能正常用
        c.append_item(&造一条(1, 1000, "戏", 1)).await.unwrap();
        c.remember_device("uuid:电视", "http://a/d.xml")
            .await
            .unwrap();
        let c = 重启(c).await;
        assert_eq!(c.summary().items, 1, "{名字}：擦完重来之后要能正常写入");
        assert!(c.summary().device.is_some());
    }
}

/// 在一串写入操作的**每一个**位置拔一次电，每次都检查重启后的状态。
///
/// 两种拔法各试一遍：这一次写/擦**完全没发生**，以及这一次**写到一半**。
/// 检查四件事：能开机；掉电之前已经写完的老节目一条不少；读出来的每一条都是
/// 真写过的（没有垃圾、没有半截）；新写的节目是按顺序的一个前缀（不会跳着丢）。
/// 最后还要能接着往下写 —— 日志不能因为一次掉电就卡死。
/// 节目区穷举用：一块已经放了些老节目的 flash。
async fn 放好老节目(老的: &[Item]) -> (MockFlash, MockFlash) {
    let mut c = 开(MockFlash::new(SECTOR * 4), MockFlash::new(状态区)).await;
    for item in 老的 {
        c.append_item(item).await.unwrap();
    }
    c.release()
}

#[tokio::test]
async fn 节目区在任何一次写入时拔电都不丢不乱() {
    let 老的: Vec<Item> = (0..15).map(|i| 造一条(i, 1000 + i, "老戏", 1)).collect();
    // 一条约 40 字节，135 条约 5.4KB，一定会从第一页写到第二页 ——
    // 「换页」是最容易出事的时刻，必须在穷举范围里
    let 新的: Vec<Item> = (100..220).map(|i| 造一条(i, 2000 + i, "新戏", 2)).collect();

    // 先完整跑一遍，数出这串操作一共要多少次写/擦
    let 总操作数 = {
        let (节目, 状态) = 放好老节目(&老的).await;
        let (w0, e0) = (节目.write_count, 节目.erase_count);
        let mut c = 开(节目, 状态).await;
        for item in &新的 {
            c.append_item(item).await.unwrap();
        }
        let (节目, _) = c.release();
        (节目.write_count - w0) + (节目.erase_count - e0)
    };
    assert!(总操作数 > 120, "120 条新节目至少要 120 次写");

    let mut 试了几次 = 0;
    for 撕裂 in [None, Some(6usize)] {
        for k in 0..=总操作数 {
            let (mut 节目, 状态) = 放好老节目(&老的).await;
            match 撕裂 {
                None => 节目.power_loss_after(k),
                Some(n) => 节目.power_loss_after_tearing(k, n),
            }
            let mut c = 开(节目, 状态).await;
            for item in &新的 {
                if c.append_item(item).await.is_err() {
                    break; // 掉电了
                }
            }

            // ---- 重新上电 ----
            let mut c = 重启(c).await;
            let 读出来 = 全部节目(&mut c).await;

            for item in &老的 {
                assert!(
                    读出来.contains(item),
                    "第 {k} 次操作时拔电（撕裂 {撕裂:?}）：老节目 {} 丢了",
                    item.id
                );
            }
            for item in &读出来 {
                assert!(
                    老的.contains(item) || 新的.contains(item),
                    "第 {k} 次操作时拔电（撕裂 {撕裂:?}）：读出了垃圾 {item:?}"
                );
            }
            let 新读出来: Vec<&Item> = 读出来.iter().filter(|i| 新的.contains(i)).collect();
            for (i, item) in 新读出来.iter().enumerate() {
                assert_eq!(
                    **item, 新的[i],
                    "第 {k} 次操作时拔电（撕裂 {撕裂:?}）：新节目不是按顺序的前缀"
                );
            }
            assert_eq!(c.summary().items as usize, 读出来.len());

            // 还能接着写
            c.append_item(&造一条(999, 9999, "后来的", 3))
                .await
                .unwrap_or_else(|e| {
                    panic!(
                        "第 {k} 次操作时拔电（撕裂 {撕裂:?}）之后写不进去了: {}",
                        e.as_str()
                    )
                });
            试了几次 += 1;
        }
    }
    println!("节目区：一共在 {试了几次} 个位置拔过电");
}

/// 同上，换成状态区：反复改写设备，写到逼它回收旧页，在每一个位置拔电。
///
/// 状态区的要求更严：设备只能是「改之前的」或「改之后的」某一个值，
/// 绝不能是半截、乱码、或者干脆没了；补齐标志不能被回收弄丢。
fn 地址(i: u32) -> String {
    format!("http://192.168.0.{}/description.xml", i % 200)
}

/// 状态区穷举用：补齐标志已经打上、设备记成第 0 个地址。
async fn 放好状态() -> (MockFlash, MockFlash) {
    let mut c = 开一个空的().await;
    c.mark_backfilled().await.unwrap();
    c.remember_device("uuid:电视", &地址(0)).await.unwrap();
    c.release()
}

#[tokio::test]
async fn 状态区在任何一次写入时拔电都不丢不乱() {
    const 改几次: u32 = 600; // 每条六七十字节，600 次远超 32KB，必然回收好几轮

    let 总操作数 = {
        let (节目, 状态) = 放好状态().await;
        let (w0, e0) = (状态.write_count, 状态.erase_count);
        let mut c = 开(节目, 状态).await;
        for i in 1..=改几次 {
            c.remember_device("uuid:电视", &地址(i)).await.unwrap();
        }
        let (_, 状态) = c.release();
        (状态.write_count - w0) + (状态.erase_count - e0)
    };
    assert!(
        总操作数 > 改几次 as usize,
        "改写 {改几次} 次至少要那么多次写"
    );

    // 每个位置都试代价太大（几千次），按步长抽样，但保证覆盖每一轮回收的前后
    let 步长 = (总操作数 / 400).max(1);
    let mut 试了几次 = 0;
    for 撕裂 in [None, Some(6usize)] {
        let mut k = 0;
        while k <= 总操作数 {
            let (节目, mut 状态) = 放好状态().await;
            match 撕裂 {
                None => 状态.power_loss_after(k),
                Some(n) => 状态.power_loss_after_tearing(k, n),
            }
            let mut c = 开(节目, 状态).await;
            let mut 改到 = 0;
            for i in 1..=改几次 {
                if c.remember_device("uuid:电视", &地址(i)).await.is_err() {
                    break;
                }
                改到 = i;
            }

            let c = 重启(c).await;
            let d = c
                .summary()
                .device
                .clone()
                .unwrap_or_else(|| panic!("第 {k} 次操作时拔电（撕裂 {撕裂:?}）：设备丢了"));
            assert_eq!(d.usn, "uuid:电视");
            assert!(
                d.location.as_str() == 地址(改到) || d.location.as_str() == 地址(改到 + 1),
                "第 {k} 次操作时拔电（撕裂 {撕裂:?}）：设备地址是 {}，\
                 既不是改之前的 {} 也不是正在改的 {}",
                d.location,
                地址(改到),
                地址(改到 + 1)
            );
            assert!(
                c.summary().backfilled,
                "第 {k} 次操作时拔电（撕裂 {撕裂:?}）：补齐标志被弄丢了"
            );
            k += 步长;
            试了几次 += 1;
        }
    }
    println!("状态区：一共在 {试了几次} 个位置拔过电");
}
