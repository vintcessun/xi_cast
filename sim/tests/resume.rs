//! 断电续播、BOOT 换台、卡死检测，以及拿不到播放地址时该怎么办。
//!
//! 全部跑固件里那一份 `App::run`（永不返回，跑一段时间就掐掉），在假电视 +
//! 假上游 + 假 flash 上。假电视有一个播放进度钟：每被查一次「在播」就往前走 30 秒，
//! `GetPositionInfo` 报它，`Seek` 改它 —— 见 `sim::mock_tv`。

use std::sync::atomic::Ordering;
use std::time::Duration;

use xi_cast_core::app::{App, Config};
use xi_cast_core::store::{self, Catalog, Episode, Progress};
use xi_cast_core::xmtv::{API_HOST, SHARE_HOST};
use xi_cast_sim::flash::{MockFlash, SECTOR};
use xi_cast_sim::mock_tv::MockTv;
use xi_cast_sim::mock_xmtv::MockXmtv;
use xi_cast_sim::net::SimNet;

const 节目区: usize = SECTOR * 8;
const 状态区: usize = store::状态区页数 * SECTOR;

/// 三部戏，集数各不相同。
const 剧目: &[(&str, u32)] = &[("花倾蝶", 4), ("柳君拂", 3), ("春草闯堂", 2)];

/// 这一集要被查这么多次「在播」才算播完 —— 测试期间不可能自己结束，
/// 所以投出第二个地址只可能是因为别的原因（按键、卡死……）。
const 播不完: usize = 1000;

fn 快节奏() -> Config {
    Config {
        search_rounds: 1,
        scan_ms: 400,
        retry_ms: 100,
        poll_ms: 30,
        first_pages: 5,
        sync_pages: 2,
        // 每两次查询存一次进度（板子上是五分钟）
        checkpoint_ms: 60,
        ..Default::default()
    }
}

struct 台 {
    app: App<SimNet, MockFlash>,
    tv: MockTv,
    xmtv: MockXmtv,
}

fn 新flash() -> (MockFlash, MockFlash) {
    (MockFlash::new(节目区), MockFlash::new(状态区))
}

async fn 搭(polls: usize, flash: (MockFlash, MockFlash)) -> 台 {
    let tv = MockTv::start(polls).await.unwrap();
    let xmtv = MockXmtv::start(剧目).await.unwrap();
    let mut net = SimNet::pointing_at(tv.ssdp_addr, 0x1234_5678)
        .await
        .unwrap();
    net.redirect(API_HOST, xmtv.addr);
    net.redirect(SHARE_HOST, xmtv.addr);
    let catalog = Catalog::open(flash.0, flash.1).await.unwrap();
    台 {
        app: App::new(net, catalog, 快节奏()),
        tv,
        xmtv,
    }
}

/// 拔电再插上：板子的 flash 原样保留，内存里的东西全没了；电视还是那一台。
///
/// 电视必须是同一台：板子 flash 里记着它的地址。测试里要是另开一台新的，
/// 板子会按记着的地址投给老的那台（它的服务器在测试进程里还活着）。
async fn 重新上电(t: 台) -> 台 {
    let 台 { app, tv, xmtv } = t;
    let (节目, 状态) = app.catalog.release();
    let mut net = SimNet::pointing_at(tv.ssdp_addr, 99).await.unwrap();
    net.redirect(API_HOST, xmtv.addr);
    net.redirect(SHARE_HOST, xmtv.addr);
    let catalog = Catalog::open(
        MockFlash::from_snapshot(节目.snapshot()),
        MockFlash::from_snapshot(状态.snapshot()),
    )
    .await
    .unwrap();
    台 {
        app: App::new(net, catalog, 快节奏()),
        tv,
        xmtv,
    }
}

/// 跑一段时间 `run()` 再掐掉。
async fn 跑(app: &mut App<SimNet, MockFlash>, 毫秒: u64) {
    let _ = tokio::time::timeout(Duration::from_millis(毫秒), app.run()).await;
}

/// 等电视收到第一个地址（也就是真开播了）之后，再过 `毫秒` 做一件事。
fn 开播后(tv: &MockTv, 毫秒: u64, f: impl FnOnce(&MockTv) + Send + 'static) {
    let tv = tv.clone();
    tokio::spawn(async move {
        while tv.state().uris.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(毫秒)).await;
        f(&tv);
    });
}

/// 一个「接了连接就挂断」的服务器：模拟外网不通，而且**失败得很快**。
///
/// 不用一个关闭的端口来模拟：Windows 上连接被拒要等约 2 秒，测试窗口里第一次
/// 请求都还没失败，出错的那条分支根本没被走到 —— 变异测试抓到过这个假绿。
async fn 开一个马上挂断的服务() -> std::net::SocketAddr {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            drop(s);
        }
    });
    addr
}

fn slug(e: &Episode) -> String {
    String::from_utf8(e.slug.to_vec()).unwrap()
}

/// 投出去的地址里带着分享页的 slug（见假上游），据此认出是哪一集。
fn slug_of(uri: &str) -> String {
    uri.rsplit('/')
        .next()
        .unwrap()
        .trim_end_matches(".mp4")
        .to_string()
}

async fn 拿一部戏(app: &mut App<SimNet, MockFlash>, 名字: &str) -> Vec<Episode> {
    app.catalog
        .series_by_title(名字)
        .await
        .unwrap()
        .expect("节目表里该有这部戏")
        .episodes
        .to_vec()
}

// ============================================================ 断电续播

#[tokio::test]
async fn 断电之后接着那一集那一秒播() {
    let mut t = 搭(播不完, 新flash()).await;
    跑(&mut t.app, 1500).await;
    let 断电时在放 = t.tv.current_uri().expect("应该已经投出去了");
    let 存下的 = t
        .app
        .catalog
        .summary()
        .progress
        .expect("放了这么久应该存过进度");
    assert!(存下的.位置秒 > 0, "进度要有具体的秒数，不能只记这一集");

    let mut t = 重新上电(t).await;
    let 之前投过 = t.tv.state().uris.len();
    let 之前跳过 = t.tv.seeks().len();
    跑(&mut t.app, 1500).await;
    let uris = t.tv.state().uris[之前投过..].to_vec();
    assert_eq!(
        uris.first(),
        Some(&断电时在放),
        "开机第一集必须是断电时正在放的那一集"
    );
    assert_eq!(
        t.tv.seeks().get(之前跳过).copied(),
        Some(存下的.位置秒),
        "而且要跳回断电前存下的那一秒"
    );
}

#[tokio::test]
async fn 有人拿遥控器拖过进度条_存的是电视上的位置() {
    let mut t = 搭(播不完, 新flash()).await;
    // 拖到四个小时：板子要是自己数，不可能数到这么大
    开播后(&t.tv, 300, |tv| tv.set_position(4 * 3600));
    跑(&mut t.app, 1800).await;
    let p = t.app.catalog.summary().progress.unwrap();
    assert!(
        p.位置秒 >= 4 * 3600,
        "存下的应该是电视上的位置（≥ 4 小时），实际 {} 秒",
        p.位置秒
    );
}

#[tokio::test]
async fn 跳回上次那一秒要等电视真的开始播() {
    let mut t = 搭(播不完, 新flash()).await;
    t.app.sync_new().await.unwrap();
    let 戏 = 拿一部戏(&mut t.app, "花倾蝶").await;
    t.app.catalog.save_progress(戏[1].id, 1234).await.unwrap();
    // 电视每次开播都先缓冲三次查询，缓冲期间拒绝 Seek（真设备回 701）
    t.tv.set_buffering(3);

    跑(&mut t.app, 1500).await;
    let uris = t.tv.state().uris.clone();
    assert_eq!(slug_of(&uris[0]), slug(&戏[1]), "要接着第二集放");
    assert_eq!(
        t.tv.seeks(),
        vec![1234],
        "缓冲完、真开播了才跳；一投出去就跳会被电视拒绝，进度就丢了"
    );
}

#[tokio::test]
async fn 进度指向的节目不在了就随机挑一部() {
    let mut t = 搭(播不完, 新flash()).await;
    t.app.sync_new().await.unwrap();
    t.app.catalog.save_progress(999_999, 100).await.unwrap();
    跑(&mut t.app, 1500).await;
    assert!(!t.tv.state().uris.is_empty(), "进度还原不了也得照样开播");
    assert!(t.tv.seeks().is_empty(), "随机挑的就从头放，不该乱跳");
}

#[tokio::test]
async fn 不报位置的电视按集续播_也不会被当成卡死() {
    let mut t = 搭(播不完, 新flash()).await;
    t.tv.state().不报位置 = true;
    跑(&mut t.app, 2000).await;
    assert_eq!(
        t.tv.state().uris.len(),
        1,
        "电视不报位置不等于卡死。要是也算卡死，每一集都会在第三次检查时被切掉"
    );
    let p = t
        .app
        .catalog
        .summary()
        .progress
        .expect("投出去的时候就该记下这一集");
    assert_eq!(p.位置秒, 0, "报不出位置，就只能按集续播");
}

// ============================================================ BOOT 键

#[tokio::test]
async fn 播放中按_boot_立刻换一部() {
    let mut t = 搭(播不完, 新flash()).await;
    let 键 = t.app.net.换台键.clone();
    开播后(&t.tv, 300, move |_| 键.store(true, Ordering::SeqCst));
    跑(&mut t.app, 2000).await;
    assert!(
        t.tv.state().uris.len() >= 2,
        "这一集要查 {播不完} 次才播完，投出第二个地址只可能是按了 BOOT"
    );
}

#[tokio::test]
async fn 电视关着时按_boot_会清掉进度() {
    // 电视没开：搜索包发出去石沉大海（发给一个活着但不回话的 socket）。
    // 不用「指定一个没人的 IP」：Windows 上连本机没人监听的端口要等约 2 秒才被拒，
    // 八个端口探测下来十几秒，测试等不到空等的那条分支
    let xmtv = MockXmtv::start(剧目).await.unwrap();
    let 哑巴 = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut net = SimNet::pointing_at(哑巴.local_addr().unwrap(), 7)
        .await
        .unwrap();
    net.redirect(API_HOST, xmtv.addr);
    net.redirect(SHARE_HOST, xmtv.addr);
    let (节目, 状态) = 新flash();
    let catalog = Catalog::open(节目, 状态).await.unwrap();
    let cfg = Config {
        scan_ms: 200,
        ..快节奏()
    };
    let mut app = App::new(net, catalog, cfg);
    app.sync_new().await.unwrap();
    let 戏 = 拿一部戏(&mut app, "花倾蝶").await;
    app.catalog.save_progress(戏[1].id, 1234).await.unwrap();

    app.net.换台键.store(true, Ordering::SeqCst); // 按了一下
    跑(&mut app, 2000).await;
    drop(哑巴);
    assert!(
        app.catalog.summary().progress.is_none(),
        "电视没开时按 BOOT，进度要清掉；按键的意思是「换一部」，不能攒着"
    );
}

// ============================================================ 拿不到播放地址

#[tokio::test]
async fn 外网没通时不往下跳也不动存档() {
    // 停电恢复的典型情形：局域网先通，路由器拨号上网要再等一两分钟
    let mut t = 搭(播不完, 新flash()).await;
    t.app.sync_new().await.unwrap();
    let 戏 = 拿一部戏(&mut t.app, "花倾蝶").await;
    // 续播点特意放在**最后一集**：要是代码把「外网不通」当成「这一集坏了」跳过去，
    // 这部戏就放完了、进度就被清掉 —— 放在中间的话，跳两集就会被「连续没视频」
    // 的保护拦下来，测不出这个错
    t.app.catalog.save_progress(戏[3].id, 1234).await.unwrap();

    let 挂断 = 开一个马上挂断的服务().await;
    t.app.net.redirect(SHARE_HOST, 挂断);
    跑(&mut t.app, 1500).await;
    assert!(
        t.tv.state().uris.is_empty(),
        "外网不通就一集都投不出去 —— 但也不能往前跳"
    );
    assert!(
        t.xmtv.请求过.lock().unwrap().is_empty(),
        "这段时间分享页一次都不该真的请求到"
    );
    assert_eq!(
        t.app.catalog.summary().progress,
        Some(Progress {
            episode_id: 戏[3].id,
            位置秒: 1234
        }),
        "存档一个字都不能动"
    );

    // 外网通了
    t.app.net.redirect(SHARE_HOST, t.xmtv.addr);
    跑(&mut t.app, 1500).await;
    let uris = t.tv.state().uris.clone();
    assert_eq!(slug_of(&uris[0]), slug(&戏[3]), "外网一通就接着最后一集放");
    assert_eq!(t.tv.seeks().first().copied(), Some(1234));
}

#[tokio::test]
async fn 页面里真的没有视频的那一集会被跳过() {
    let mut t = 搭(播不完, 新flash()).await;
    t.app.sync_new().await.unwrap();
    let 戏 = 拿一部戏(&mut t.app, "花倾蝶").await;
    t.app.catalog.save_progress(戏[0].id, 0).await.unwrap();
    t.xmtv.没视频.lock().unwrap().insert(slug(&戏[0]));

    跑(&mut t.app, 1500).await;
    let uris = t.tv.state().uris.clone();
    assert_eq!(
        slug_of(&uris[0]),
        slug(&戏[1]),
        "坏掉的第一集跳过，从第二集开始放"
    );
}

#[tokio::test]
async fn 连着好几集都没视频时不再往下跳() {
    // 上游出了问题（比如 WAF 回了一个 200 的验证页）时，每一集看起来都像「没有视频」。
    // 要是照样一集集往下跳，一会儿就把整部戏跳完了，存档也跟着毁了
    let mut t = 搭(播不完, 新flash()).await;
    t.app.sync_new().await.unwrap();
    let 戏 = 拿一部戏(&mut t.app, "花倾蝶").await;
    t.app.catalog.save_progress(戏[0].id, 0).await.unwrap();
    t.xmtv.全都没视频.store(true, Ordering::SeqCst);

    跑(&mut t.app, 1500).await;
    let 请求过 = t.xmtv.请求过.lock().unwrap().clone();
    let 前三集: Vec<String> = 戏[..3].iter().map(slug).collect();
    assert!(
        请求过.iter().all(|s| 前三集.contains(s)),
        "跳过两集之后就该怀疑上游、停在第三集上重试，不该再往下请求: {请求过:?}"
    );
    assert!(
        请求过.iter().filter(|s| **s == 前三集[2]).count() >= 2,
        "第三集应该被重试了好几次: {请求过:?}"
    );
    assert!(t.tv.state().uris.is_empty());
}

// ============================================================ 卡死检测

#[tokio::test]
async fn 电视说在播但画面不动就换下一集() {
    let mut t = 搭(播不完, 新flash()).await;
    // 关掉时长上限，确认起作用的是「位置不动」这一条
    t.app.cfg.episode_max_ms = 0;
    // 电视端 DLNA 应用卡死：照样报 PLAYING，但进度不走了
    开播后(&t.tv, 400, |tv| tv.state().冻住 = true);
    跑(&mut t.app, 2500).await;
    assert!(
        t.tv.state().uris.len() >= 2,
        "画面冻住之后应该判成卡死、换下一集"
    );
}

#[tokio::test]
async fn 暂停着不算卡死也不算超时() {
    let mut t = 搭(播不完, 新flash()).await;
    // 时长上限设得很短 —— 但暂停的时间不该算进去
    t.app.cfg.episode_max_ms = 1500;
    开播后(&t.tv, 300, |tv| tv.state().暂停 = true);
    跑(&mut t.app, 3000).await;
    assert_eq!(
        t.tv.state().uris.len(),
        1,
        "有人按了暂停去干别的，这一集不能被当成卡死或者超时切掉"
    );
}
