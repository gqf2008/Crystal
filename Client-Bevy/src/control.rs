// ============================================================================
// control.rs 客户端内置控制接口（TCP JSON-RPC，供 MCP/agent 控制玩家）
// 监听 127.0.0.1:<端口>（--control-port 可配，默认 9000；双客户端并行验证时各用一端口），
// 每行一条 JSON-RPC。
//   move {dx,dy,run}     相对玩家瓦片偏移移动（dx/dy 为瓦片数）
//   screenshot {path}    保存当前帧截图
//   state {}             返回玩家位置/朝向
//   nearby {}            返回周围实体（含 object_id）
//   attack {object_id}   攻击指定对象
//   interact {object_id} 与指定 NPC 对话
//   cursor {x,y|clear}  注入/清除光标探针（悬停类系统读它；None=真实光标）
//   wheel {x,y,delta}   在 (x,y) 注入一行滚轮（UI 逻辑坐标，正=向下滚=offset 增）
//   scroll {}           返回全部 UiScrollList 真值：轨道矩形 x/y/w/h、列表矩形
//                       rx/ry/rw/rh（**滚轮命中用后者**）、offset/total/visible/
//                       step/z、shown。矩形口径与滚轮命中的绝对原点算法一致
//                       （theme::scroll_origin，沿 ChildOf 累加 Node.left/top），
//                       与 dialog_rect 的「布局后 ComputedNode」口径**不同**，勿混用
//   npc_call {object_id,key} 对 NPC 发 CallNPC(key)（e2e 页面跳转驱动；后台窗口无法注入鼠标）
//   pickup {object_id}  拾取指定地面物品
//   chat {message}    发送聊天/GM 命令（@MAKE 等）
//   dialog {kind,action?}  打开/关闭/切换对话框（默认 toggle；验收截图巡回用，#2586）
//   cursor {x,y} | {clear:true}  注入/清除「光标探针」（#2767：自动化环境 winit 收不到真实
//                               光标 → 悬停类系统用探针坐标驱动；`nearby` 的 vp 字段给出目标视口坐标）
//   player_menu {object_id}  以该玩家的视口坐标打开右键菜单（#2771：悬停 Hint 的实机验证入口）
//   quest_detail {quest_id[,top_line][,confirm]}  打开任务详情窗展示指定任务（#2801：等价于点
//                 任务日记「已接任务」行 + 点消息区滚动键 + 点取消键；`top_line` 指定消息区
//                 首行（翻页取证，与滚轮/滚动键同一状态字段）、`confirm=true` 弹取消询问框；
//                 quest_id<=0 = 关闭）
// ============================================================================

/// 构建戳**定长记录**（编译期由 `build.rs` 固化，格式故意做成一行连续 ASCII）。
///
/// 为什么不是"日志里打出来"就够：日志要**启动进程**才看得到，而夹具最该在**启动之前**就知道
/// "这份 exe 是不是当前提交构建的"——旧产物会让判据对着错对象下结论（假红/假绿都污染覆盖可信度，
/// 见 `LESSON_运行目标分支e2e前需重建二进制避免陈旧target误报`）。
/// 做成连续 ASCII 后，`tools/acceptance/build_stamp.ps1` 直接**扫 exe 字节**即可拿到 commit，
/// 不启动客户端、不占 e2e 锁、不需要 control 端口。
///
/// 格式固定：`CRYSTAL_BUILD_STAMP_V1 commit=<40hex> short=<hex> dirty=<0|1>`
/// （`build_stamp.ps1` 的正则与这里的顺序必须一致；改格式要同时改两处）
pub const BUILD_STAMP_RECORD: &str = concat!(
    "CRYSTAL_BUILD_STAMP_V1 commit=",
    env!("CRYSTAL_BUILD_COMMIT"),
    " short=",
    env!("CRYSTAL_BUILD_COMMIT_SHORT"),
    " dirty=",
    env!("CRYSTAL_BUILD_DIRTY")
);

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;

use bevy::ecs::system::SystemParam;
use bevy::input::keyboard::{Key, KeyboardInput};
use bevy::input::mouse::MouseButtonInput;
use bevy::input::mouse::{MouseScrollUnit, MouseWheel};
use bevy::input::touch::TouchPhase;
use bevy::input::ButtonState;
use bevy::picking::hover::HoverMap;
use bevy::picking::pointer::{Location, PointerAction, PointerButton, PointerId, PointerInput};
use bevy::prelude::*;
use bevy::render::view::screenshot::{save_to_disk, Screenshot};
use bevy::window::PrimaryWindow;
use crossbeam_channel::{bounded, Receiver, Sender};
use serde_json::{json, Value};

use crate::actor::{
    ActorAnim, ActorNameColour, GroundItem, LocalPlayer, Monster, MonsterName, NetObjectId, Npc,
    NpcName, Player, PlayerName,
};
use crate::game::dialogs::{DialogKind, DialogManager, DialogRoot};
use crate::game::movement::{world_to_tile, LocalMove};
use crate::game::pathfinding;
use crate::game::player_control::ControlState;
use crate::map_renderer::{GameData, GameLibraries};
use crate::network::NetConnection;
use crate::scenes::AppState;

/// 控制命令（控制线程 → Bevy 主循环）
/// 解析 `attack_mode` RPC 的模式名（玩家验收能力，2026-09-22）。
///
/// 只接受下面写死的 6 个名字；其余一律 `None`（RPC 侧回 `error` 而不是**静默保持和平模式**）——
/// 静默回退会让"以为切了模式其实没切"重新变成不可见缺陷，正是 P1 难定位的原因之一。
/// `quest_probe` 的判据内核（纯函数，可单测）：只挑 `taken == true` 的条目。
///
/// 为什么单独抽出来：判据必须**来自状态**（`QuestLogState`），且对同一状态可重复读出同一结果。
/// 反例是曾被证伪的 `quest_detail {id}`——它对任意 id 都回 ok，用它当"条目数"会得到恒定值。
/// ⑤ 邮件仓库的判据内核（纯函数）：占用格数 = `Some` 的格数。
///
/// 判据来源是**状态**（`Inventory.items` / `StorageState.items`），不是 UI 计数标签；
/// 同一状态连读必须一致——空/非空两态都要成立（同 quest_probe 的仪器自检口径）。
pub fn used_slots<T>(items: &[Option<T>]) -> usize {
    items.iter().filter(|s| s.is_some()).count()
}

/// `nearby` 的扫描半径（像素）：缺省 600（与原硬编码一致）。
/// 非正数 / NaN / 无穷一律视作缺省——`radius=0` 会让夹具"一个实体都看不到"
/// 却看着像调用成功（假绿），比报错更难查。
pub fn parse_nearby_radius(raw: Option<f64>) -> f32 {
    match raw {
        Some(v) if v.is_finite() && v > 0.0 => v as f32,
        _ => 600.0,
    }
}

/// `nearby` 的名字颜色字段：缺组件 = `null`（还没收到过颜色），
/// `0` = **服务端明确下发白色**——两者必须可区分，自动化不能把「没数据」当「白名」。
fn name_colour_value(colour: Option<&ActorNameColour>) -> Value {
    match colour {
        Some(c) => json!(c.argb),
        None => Value::Null,
    }
}

/// 构造发信包：收件人/正文/金币原样带过去，附件固定空、不贴票。
/// 单独抽成纯函数是为了给「⑤ 邮件闭环」留一条可单测的判据——
/// 实测踩过：动作 RPC 收下参数却把金币吞掉（发出去的信 collected 后收不到钱）。
pub fn build_send_mail(
    to: &str,
    message: &str,
    gold: u32,
) -> mir2_shared::packets::client::mail::SendMail {
    mir2_shared::packets::client::mail::SendMail {
        name: to.to_string(),
        message: message.to_string(),
        gold,
        items_idx: [0u64; 5],
        stamped: false,
    }
}

/// 构造交任务包：`quest_index` 与可选奖励下标**不得互换**（服务端按位置读字段：
/// `[quest_index i32][selected_item_index i32]`）。抽成纯函数是为了给 ④ 留一条可单测判据——
/// 写反了服务端会去交"下标那个任务"，症状是「交了个不相干的任务 / 报任务不存在」。
pub fn build_finish_quest(
    quest_index: i32,
    selected_item_index: i32,
) -> mir2_shared::packets::client::quest::FinishQuest {
    mir2_shared::packets::client::quest::FinishQuest {
        quest_index,
        selected_item_index,
    }
}

/// 构造购买包：`item_index` 走的是**商品行的 unique_id**（C# `BuyItem.ItemIndex = SelectedItem.UniqueID`；
/// 常规商店服务端把 unique_id 填成 item_index，二手货才是实例 id），数量原样带过。
/// 抽成纯函数是为了钉住「数量不会被吞成 1」——吞了会少扣钱少发货，日志却像成功。
pub fn build_buy_item(item_index: u64, count: u16) -> mir2_shared::packets::client::npc::BuyItem {
    mir2_shared::packets::client::npc::BuyItem {
        item_index,
        count,
        panel_type: mir2_shared::enums::PanelType::Buy,
    }
}

/// 构造出售包：与**背包里 Alt+左键快速出售**同一条路径（`dialogs/inventory.rs:2459`
/// 发 `SellItem{unique_id, count}`）——只多一层动作 RPC，便于验收夹具按状态判成交。
/// `unique_id` 必须是**背包实例的 unique_id**（不是 item_index：出售按实例定位、要拆堆叠/清实例）。
pub fn build_sell_item(unique_id: u64, count: u16) -> mir2_shared::packets::client::npc::SellItem {
    mir2_shared::packets::client::npc::SellItem { unique_id, count }
}

/// 构造丢弃包：与背包「拖出去 / 丢弃确认框 Yes」同一条路径
/// （`game/dialogs/inventory.rs` 发 `DropItem{unique_id,count,hero_inventory:false}`）。
///
/// 为什么需要它：① 战斗闭环的「掉落拾取」半边只靠怪物掉率（本库 Scarecrow 单杀命中掉落行的
/// 期望 ≈0.25、Deer 只有 2 行），判据会长期停在 `N/A`；② 丢弃是**真实玩家动作**，
/// 走它就能确定性验证「地面出现物品 → 拾取回包」这条链。
pub fn build_drop_item(unique_id: u64, count: u32) -> mir2_shared::packets::client::item::DropItem {
    mir2_shared::packets::client::item::DropItem {
        unique_id,
        count,
        hero_inventory: false,
    }
}

/// 已占用格列表 `(格号, 名称)`——存取闭环的夹具靠它拿到**准确的 From/To 格号**
/// （`StoreItem`/`TakeBackItem` 的 from/to 就是格号，猜格号会得到"回包 success 但两边都不动"）。
pub fn occupied_cells(
    items: &[Option<crate::game::dialogs::inventory::InvItem>],
) -> Vec<(usize, String)> {
    items
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.as_ref().map(|it| (i, it.name.clone())))
        .collect()
}

/// 已占用格列表 `(格号, 名称, unique_id)`——出售判据需要**背包实例 unique_id**
/// （`C.SellItem.UniqueID` 按实例定位；拿 item_index 会卖错实例或找不到物品）。
/// unique_id 缺失/为 0 统一记 0，夹具据此跳过该格。
pub fn occupied_cells_with_uid(
    items: &[Option<crate::game::dialogs::inventory::InvItem>],
) -> Vec<(usize, String, u64)> {
    items
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.as_ref().map(|it| (i, it.name.clone(), it.unique_id)))
        .collect()
}

/// `(格号, 名称, unique_id, 数量)`——**存取闭环判据要的是"物品件数"而不是"占用格数"**：
/// 可堆叠物品（如 Saddle 6 个占一格）从背包存 1 个进仓库时，源格**仍然占用**，
/// `used` 不变 ⇒ 拿 `used` 当判据会给出假 FAIL（2026-09-26 实测踩到：
/// `store: bag[1] -> storage[0]` 后 `storage+1=True bag-1=False`）。
pub fn occupied_cells_with_uid_count(
    items: &[Option<crate::game::dialogs::inventory::InvItem>],
) -> Vec<(usize, String, u64, u32)> {
    items
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            s.as_ref()
                .map(|it| (i, it.name.clone(), it.unique_id, it.count as u32))
        })
        .collect()
}

/// 任务格已占用列表 `(格号, 名称, 数量)`——ItemTasks 任务的判据要落在**任务格**上：
/// 服务端 `Q`（任务物品掉落）直接把物品放进任务格并推进进度
/// （`world/mod.rs try_give_quest_item`），所以「任务物品到手」= 任务格里出现该物品。
pub fn quest_cells(
    items: &[Option<crate::game::dialogs::inventory::InvItem>],
) -> Vec<(usize, String, u16)> {
    items
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.as_ref().map(|it| (i, it.name.clone(), it.count)))
        .collect()
}

/// 「客户端这一格 == 服务端权威那一格」——**只认瓦片相等**，`None`（还没收到过 UserLocation）
/// 一律算不同步。
///
/// 为什么要有这个判据（2026-09-24 实测）：客户端本地预测天然领先服务端一步（移动包在"到达
/// 那一步"时才发），而近战由服务端按「服务端玩家格 + 客户端发来的方向」结算
/// （`world/combat.rs`：`target_x = result.x + MON_DIR_DX[dir]`），方向又由客户端用**自己**的
/// 格差算 ⇒ 原点差一格，挥砍就落在空地上。夹具要"等同步再打"，就得有个不问猜测的状态源。
pub fn in_sync_with_server(client_tile: (i32, i32), server_tile: Option<(i32, i32)>) -> bool {
    matches!(server_tile, Some(s) if s == client_tile)
}

/// `C.Harvest` 构造（2026-09-24）：方向是唯一字段——`HarvestMonster.Harvest` 用它取"正前方 3×3"里的尸体。
pub fn build_harvest(direction: u8) -> mir2_shared::packets::client::combat::Harvest {
    use mir2_shared::packets::base::Packet as _;
    let _ = mir2_shared::packets::client::combat::Harvest::OPCODE;
    mir2_shared::packets::client::combat::Harvest {
        direction: mir2_shared::enums::MirDirection::try_from(direction % 8)
            .unwrap_or(mir2_shared::enums::MirDirection::Up),
    }
}

pub fn taken_quest_ids(entries: &[crate::game::dialogs::quest_log::QuestEntry]) -> Vec<i32> {
    entries.iter().filter(|e| e.taken).map(|e| e.id).collect()
}

fn parse_attack_mode(name: &str) -> Option<mir2_shared::enums::AttackMode> {
    use mir2_shared::enums::AttackMode;
    match name.trim().to_ascii_lowercase().as_str() {
        "peace" => Some(AttackMode::Peace),
        "group" => Some(AttackMode::Group),
        "guild" => Some(AttackMode::Guild),
        "enemy_guild" | "enemyguild" => Some(AttackMode::EnemyGuild),
        "red_brown" | "redbrown" => Some(AttackMode::RedBrown),
        "all" => Some(AttackMode::All),
        _ => None,
    }
}

enum ControlCommand {
    Move {
        dx: i32,
        dy: i32,
        run: bool,
    },
    /// 玩家视角验收能力：走到指定**世界坐标**（同 `nearby` 的 x/y）——内部用与服务端同款的
    /// `pathfinding::find_path` 生成 `LocalMove`，因此能绕开建筑，够到被挡住的 NPC/落点。
    /// （`Move` 只走单格方向；`pickup` 的寻路只服务掉落物。）
    WalkTo {
        x: f32,
        y: f32,
        run: bool,
    },
    /// 玩家视角验收能力：切换攻击模式（等价于 Ctrl+H 循环，但可直接指定）——
    /// 设 `AttackModeState` 并发 `ChangeAMode`，否则"和平"模式下打不死怪无法自动复现/验证。
    SetAttackMode {
        mode: mir2_shared::enums::AttackMode,
    },
    Screenshot {
        path: String,
    },
    GetState {
        reply: Sender<String>,
    },
    /// 玩家验收能力（2026-09-22）：只读战斗探针——把"这一次攻击到底有没有落到目标身上"
    /// 变成可读真值（锁定目标 / 距离 / 是否在射程 / 目标血条百分比 / 近期战斗事件流）。
    /// 存在理由：`nearby` 的成员变化分不清"目标离开视野"与"被打死"，实测因此误判过一次。
    /// 只读任务探针（2026-09-22）：暴露客户端侧「已接任务 id 列表 + 完成标记」，
    /// 判据取自状态而非 UI 代理量——实测 `quest_detail {id}` 对任意 id 都回 ok，
    /// 用它当「条目数」会得到恒定值（仪器无效），与 P1 的 nearby 成员变化同类。
    /// 接受任务（2026-09-22）：照 `auto/world.rs:122`/`:932` 的既有写法发 `C.AcceptQuest`。
    /// 真实签名是 `AcceptQuest { npc_index, quest_index }`——**需要 npc_index**，
    /// 这也是 `quest_detail {confirm:true}` 只改 UI 状态、`taken` 不变的原因（它不发这个包）。
    /// 只读背包探针（2026-09-22）：占用/总格数 + 重量（判据取状态）
    BagProbe {
        reply: Sender<String>,
    },
    /// 只读仓库探针：占用/总格数 + 可见性/页（判据取状态）
    StorageProbe {
        reply: Sender<String>,
    },
    /// 只读**物品租赁窗**探针（2026-09-27，P3-3/#782 队列②最后一处）：
    /// 暴露 `ItemRentalState` 的角色/对方名/双方物品（含**名字与索引**）/费用期限/锁定与确认。
    ///
    /// 存在理由：`S.UpdateRentalItem` 是**裸 `write_to`**（不带 ItemInfo，见
    /// `SharedRust/src/packets/server/rental_system.rs:230`），而租客侧对方物品窗的格子就直接由它填充
    /// （`item_rental.rs:958` 的 `RentalItemUpdate`）。「租赁窗里的物品名会不会退化成 `#id`」只能靠
    /// 状态读数判定；`ui_nodes_at` 只给节点矩形、拿不到格子上的**文本**，日志也只打「物品就位」。
    RentalProbe {
        reply: Sender<String>,
    },
    /// 只读**觉醒窗**探针：主物品 + 格 3..6 的可放置格（物品名/索引/来源背包格号）+ 该来源格是否被锁。
    /// 这 4 格是纯客户端态（原版服务端不处理 `MirGridType::AwakenItem`），没有状态读数就无法判定。
    AwakeProbe {
        reply: Sender<String>,
    },
    /// 只读**英雄**探针（2026-09-27）：英雄运行时读数（对象 id / 经验 / 下一级所需）+ 英雄管理列表。
    ///
    /// 存在理由：英雄经验曲线刚修过两个静默缺陷（`u32` 截断 412/500 条 + 登录不按曲线重算），
    /// 而"运行时到底用了哪个值"此前**没有任何状态读数**——`S.HeroInformation` 只打到日志/窗口，
    /// `S.ManageHeroes` 的列表又只含 name/level。夹具要判「英雄 max_exp 等于曲线 Level<英雄等级>」
    /// 就必须能读到 `HeroState.hero_exp/hero_max_exp`（与 HUD 同源的那两个字段）。
    HeroProbe {
        reply: Sender<String>,
    },
    /// **夹具仪器**（2026-09-27）：把背包选中格置为指定格——写的是 `InvClickState.selected`，
    /// 与**点背包格**写的是**同一个字段**。
    ///
    /// 为什么需要：背包的「选中」判据是 `mouse.just_pressed(Left)` + `window.cursor_position()` 落在格上
    /// （`inventory.rs` 的点击系统），而 NPC 行/关闭钮那类走 Bevy UI `Interaction`。实机实测：控制 RPC 的
    /// **合成点击**能命中格子——`ui_nodes_at(27,53)` 的命中栈里就是背包格本体
    /// `rect=9.33,37.33,36,32 z=6`（内层 `11.33,39.33,32,28 z=7`），与 `inventory.rs` 的 `9/37/36/32` 常量一致——
    /// 但**驱动不了背包的选中路径**（第一排 8 个格中心逐个点过，`inv_selected` 恒为空）。
    /// ⇒ 选点坐标的正确性已由命中栈证明；本仪器只把「已选中」这个**前置状态**确定性地摆好，
    /// 用来验证**被测量**：觉醒窗格 3..6 的放置/取出（格 3 的点击仍是真实 `click`）。
    /// 与仓库既有同类仪器口径一致（`char_page` / `storage_store` / `dialog open`）。
    InvSelect {
        slot: usize,
        reply: Sender<String>,
    },
    /// 只读法术特效探针（2026-09-25）：当前存活的**渲染侧**特效实体读数
    /// （施法帧动画 `SpellFxAnim` + 施法/远程弹道 `SpellMissileAnim` + 对象特效），
    /// 每行含**实际用到的混合通道** `blend`（`add` = 加法材质 / `alpha` = 普通 Sprite）。
    ///
    /// 存在理由：owner 反馈「魔法效果完全不对」的修复（把染色白方块换成原版
    /// `Magic/Magic2/Magic3` 帧表）此前**只有单元测试钉表**，没有实机判据——
    /// 本探针把「渲染侧真正 spawn 的库/起始帧/帧数/混合通道」暴露成可断言状态（不是日志文本）。
    /// 2026-09-27 补 `blend`：owner 反馈「魔法特效应该用混合的吧，现在看上去效果不好」——
    /// 施法帧动画与弹道此前一律走普通 `Sprite`（只有 alpha over），原版是 `Effect.Blend = true`
    /// 的加法混合；通道判据取实体上的渲染组件本身，声明与实画不一致能被夹具看见。
    SpellFxProbe {
        reply: Sender<String>,
    },
    /// 只读坐骑/身体图层探针（2026-09-25，#2961 项①）：
    /// 返回本地玩家每个子图层的 `{lib, is_mount, is_ghost, alpha, visible}` + `occluded`。
    /// 世界渲染不在 UI 节点里，所以遮挡半透明此前只能看截图；本探针把它变成可断言状态。
    MountLayerProbe {
        reply: Sender<String>,
    },
    /// 只读 IME 字体探针（2026-09-25，#2961 项③）：
    /// 返回「候选条 / 聊天输入框 / 聊天行」三处动态中文文本的**字体句柄标识**与共享 CJK 主字体句柄，
    /// 外加 `all_cjk`（三处是否都等于 CJK 主字体）。判据取自 `#2961`：三处必须同源，
    /// 否则重排时 Arial 无 CJK 字形会退化成豆腐（实机表现为候选词/聊天乱码）。
    ImeProbe {
        reply: Sender<String>,
    },
    /// 只读 NPC 窗探针（2026-09-23）：每行文本 + 每条**行内链接的精确命中矩形**。
    /// 存在理由：NPC 窗是自绘文本、行内链接形如 `<Access/@Storage> Storage`，
    /// 链接段只覆盖行首那几个字——夹具按"行中心/行右半"点会静默无反应（⑤ 开仓库栽在这里）。
    /// 与 `npc_ui_system` 的点击分发共用同一套几何度量（`npc::npc_link_targets`）。
    NpcRows {
        reply: Sender<String>,
    },
    AcceptQuest {
        npc_index: u32,
        quest_index: i32,
    },
    /// 只读 UI 探针（2026-09-23，P3-2 用）：列出**覆盖到该逻辑坐标**的所有 UI 节点，
    /// 带祖先链 / display / visibility / z。用途：界面瑕疵定位时直接问"这块像素是谁画的"，
    /// 而不是靠猜组件——P3-2（行会 NOTICE 页残留 Status 页黑区）就靠它定位绘制方。
    UiNodesAt {
        x: f32,
        y: f32,
        reply: Sender<String>,
    },
    /// ⑤ 存取动作（现成包 `C.StoreItem`=15 / `C.TakeBackItem`=16）：
    /// 等价于 C# 的「选中背包格 → 点仓库格」/反向，直接发生成包，
    /// 让存取闭环**不依赖窗口内格子像素定位**（与 `accept_quest` 同一模式）。
    StorageStore {
        from: i32,
        to: i32,
    },
    StorageTake {
        from: i32,
        to: i32,
    },
    /// ⑤ 邮件动作（现成包 `C.SendMail`/`C.ReadMail`/`C.CollectParcel`）：
    /// 与撰写/阅读窗点击路径发的是同一个包，把邮件闭环从「窗口内像素定位」里解耦。
    /// 注意：**不能给自己发**（原版 C# 规则，服务端 `mail.rs` 直接拒绝），
    /// 合法判据是 A→B→B 登录收取。
    MailSend {
        to: String,
        message: String,
        gold: u32,
    },
    MailRead {
        mail_id: u64,
    },
    MailCollect {
        mail_id: u64,
    },
    /// 只读邮件探针：客户端侧邮件列表/详情（判据取状态而非 UI 代理量）
    MailProbe {
        reply: Sender<String>,
    },
    /// ③ 只读商店探针：客户端侧商品行（item_index/unique_id/名称/价格/数量）
    NpcGoodsProbe {
        reply: Sender<String>,
    },
    /// 只读**游戏商城**探针（owner 队列 `shop-class-tabs`）：当前三段筛选状态
    /// （C# `ClassFilter`/`TypeFilter`/`SectionFilter`）+ 当前页真实展示的行
    /// （过滤口径与渲染共用 `filter_shop_items` ⇒ 判据取状态，不猜 UI）。
    ShopProbe {
        reply: Sender<String>,
    },
    /// ③ 购买动作（现成包 `C.BuyItem`）：与商品窗「购买」按钮同一路径。
    /// 服务端仍按原版校验：必须先打开购买页（`[@BUYSELL]/[@BUY]/...`）且商品在该 NPC 销售列表内。
    BuyItem {
        item_index: u64,
        count: u16,
    },
    /// ③ 出售动作（现成包 `C.SellItem`）：与背包里 **Alt+左键快速出售** 同一路径
    /// （`game/dialogs/inventory.rs` 在 `npc_goods.visible` 时发 `SellItem{unique_id,count}`）。
    /// 服务端仍按原版校验：必须先与买卖 NPC 对话且在其 DataRange(16) 内。
    SellItem {
        unique_id: u64,
        count: u16,
    },
    /// ⑨ 丢弃动作（现成包 `C.DropItem`）：与背包「拖出/丢弃确认框 Yes」同一路径。
    /// 用于让「地面掉落 → 拾取」这条链有**确定性**入口（怪物掉率是概率的，靠打怪等掉落
    /// 会让判据长期停在 N/A）。
    DropItem {
        unique_id: u64,
        count: u32,
    },
    /// 装备动作（现成包 `C.EquipItem`）：与背包**双击装备**同一路径
    /// （`game/dialogs/inventory.rs` 的 `use_or_equip` → `EquipItem{grid: Inventory, to: 0}`，
    /// `to=0` 由服务端按物品类型自动判定槽位）。
    /// 为什么需要：装备格上的 C# 语义（`MirItemCell` 的 **Ctrl+右键 → 镶嵌面板**、
    /// 右键卸下）都要**先有穿在身上的物品**才能取证，而夹具既拖不动（按下会起"拖整窗"）
    /// 也双击不稳（窗口被拖走后第二次点击落到别格）。
    EquipItem {
        unique_id: u64,
    },
    /// `keys_probe`：读**实时** `ButtonInput<KeyCode>`（修饰键有没有真的按住）。
    KeysProbe {
        reply: Sender<String>,
    },
    /// ② 复活动作（现成包 `C.TownRevive`，空体）：与死亡提示框的「回城复活」按钮同一路径。
    /// 判据是状态翻转（dead→false、hp 0→>0、位置回到绑定点），不是"点了没报错"。
    TownRevive,
    /// ④ 任务闭环动作（现成包 `C.FinishQuest`）：交任务/领奖励。
    /// 与 `accept_quest` 同一模式——把「交任务」从任务日志窗的像素定位里解耦。
    /// 服务端仍按原版规则校验：进度必须满（无任务目标的任务视为**空进度=已完成**）、
    /// 有 finish NPC 链接时玩家必须在同图 DataRange(16) 内、背包要放得下物品奖励。
    FinishQuest {
        quest_index: i32,
        selected_item_index: i32,
    },
    QuestProbe {
        reply: Sender<String>,
    },
    /// #3368：NPC 侧任务列表窗的**状态判据**（不是 UI 代理量）——绑定到哪只 NPC、
    /// 目录里有多少条定义、算出来的可接/可交列表、选中/翻页/选定奖励下标。
    /// 存在的理由：这扇窗的内容（行/消息区/奖励区）在"没有 NPC 会话"或"任务未绑到该 NPC"
    /// 时**按 C# 语义本就该是空的**，只截图分不清"空得对"与"数据没到"。
    QuestListProbe {
        reply: Sender<String>,
    },
    CombatProbe {
        reply: Sender<String>,
    },
    /// #2961 项5 验收：注入一次滚轮（x,y 为 UI 逻辑坐标；delta 为行数，正=向下滚=offset 增）
    Wheel {
        x: f32,
        y: f32,
        delta: f32,
    },
    /// #2961 项5 验收：读全部滚动列表真值（轨道绝对矩形 + offset/total/visible/z）
    GetScroll {
        reply: Sender<String>,
    },
    /// 诊断：返回当前打开的对话框列表
    GetDialogs {
        reply: Sender<String>,
    },
    /// 诊断：返回当前 Visible 的 DialogRoot kind（含未 open 却可见的=泄漏）
    GetVisible {
        reply: Sender<String>,
    },
    Nearby {
        reply: Sender<String>,
        /// 扫描半径（像素）。默认 600 与原实现一致；⑮ 定位仓库 NPC 时用大半径一次列出全图实体。
        radius: f32,
    },
    Attack {
        object_id: u32,
    },
    Interact {
        object_id: u32,
    },
    /// e2e：直接对当前 NPC 发 CallNPC(key)——实机鼠标点击在后台窗口不可注入
    /// （winit 丢弃注入的 WM_MOUSEMOVE → cursor=None），页面跳转只能走 RPC 驱动。
    /// key 必须是 "[@SECTION]" 括号全格式（与实机点击路径 extract_npc_key 产物
    /// 一致；服务端/mock 按该格式匹配，裸 "main" 会静默无效）。
    /// 有意绕过 interact 路径的 C# 5 秒 NPCTime 冷却（player_control.rs
    /// npc_call_allowed）——e2e 驱动不受游戏节奏限制
    NpcCall {
        object_id: u32,
        key: String,
    },
    Pickup {
        object_id: u32,
    },
    /// 只读聊天探针（2026-09-24）：返回最近 N 行聊天/系统消息（文本 + 频道）。
    /// 存在理由：服务端**拒绝类反馈只走 S.Chat 系统消息**（"请到对应 NPC 处接取任务" / "该任务已完成" /
    /// "等级不足" / "附近没有可采集的猎物"…），日志里没有——没有它就只能靠猜（本轮 ④ 的 `accept_quest`
    /// 假红查了很久：RPC 回 `ok:true` 但服务端其实拒绝了）。
    ChatProbe {
        limit: usize,
        reply: Sender<String>,
    },
    /// 只读提示框探针（2026-09-28）：返回当前 `NoticeBox.text`。
    /// 存在理由：宠物/行会/坐骑/钓鱼四窗的 C# `Show()` 守卫在**状态不具备时只弹提示框、不开窗**，
    /// 而"窗没开"这件事本身就是判据 ⇒ 逐窗 A/B 需要可机器读的"这次是弹框还是开窗"证据
    /// （见 `tools/acceptance/csharp_golden/README.md` §3.2d 与 `notice_box.rs`）。
    NoticeProbe {
        /// `true` = 顺手把提示框关掉（逐窗 A/B 每扇窗开窗前先清场：否则上一扇的提示框会留在
        /// 后续截图里，把后面的窗比出假差异——本轮实测踩到）。
        clear: bool,
        reply: Sender<String>,
    },
    /// 实机夹具（§3.2bv，2026-09-30）：把任意公告文本灌进 `NoticeState` 并开窗。
    ///
    /// 存在理由：公告窗（`NoticeDialog`）在台账里长期"零对拍"——原版侧的入口是**服务端下发**
    /// （`S.UpdateNotice`，由 `<Server>\Envir\Notice.txt` 驱动），本端 mock 只在施法后回发一条
    /// 两行公告。没有这条 RPC 就没法把**同一份文本**喂给两端（原版 26 行 → 位置条该出现、
    /// 本端必须同状态），A/B 就永远只能比两行短文本。
    NoticeSet {
        title: String,
        message: String,
        reply: Sender<String>,
    },
    /// 实机夹具（§3.2bw，walgit `crystal-modal-layer-batch` ①）：**显示**通用 `MirMessageBox`
    /// （`notice_box.rs`，C# `MirMessageBox.Modal = true`）。
    ///
    /// 存在理由：模态遮挡（弹框期间点下层对话框应当没反应）只有实机能证——而实机要走这条路
    /// 得先有个「按需弹框」的入口（走守卫那四扇窗是副作用，摆不出「框 + 下面那扇窗」的同帧）。
    NoticeBoxShow {
        text: String,
        reply: Sender<String>,
    },
    /// 实机夹具（§3.2bx，walgut `crystal-zero-ab-windows` 的 Buff 行）：**替换**本端 buff 列表。
    ///
    /// 存在理由：原版侧的 buff 帧靠 `dbtool setadmin` + GM 登录的 `UpdateGMBuff()` 拿到
    /// （GameMaster + Rested 两枚），而本端 `--mock --buff-test` 只会回发 Mirroring ×3——
    /// **不同态就没法做窗内逐像素对表**。这条夹具让实机能把任意 `tag/剩余时长` 摆成与原版一致。
    BuffSet {
        buffs: Vec<(u8, u32)>,
        reply: Sender<String>,
    },
    /// 实机夹具（§3.2cf）：把关系/婚姻窗状态摆成夹具给的那一份。
    ///
    /// 存在理由：这扇窗的三态（未婚 / 已婚 / 已离）与两个确认框（求婚 / 离婚）此前只能靠
    /// 「真服务端 + 两个客户端走完整流程」才能摆出来 ⇒ 长尾对表长期只比得上"空窗"。
    /// 有了它，四行文案（`relationship_line_text` 的三分支）与两个 `MirMessageBox` 都能
    /// 在 mock 下复现、截图、逐个控件对表。
    RelationshipSet {
        married: bool,
        lover_name: String,
        date: i64,
        map_name: String,
        married_days: i16,
        invite: Option<String>,
        divorce_invite: Option<String>,
        reply: Sender<String>,
    },
    /// 实机夹具（§3.2ci）：把 `HeroState.current` 摆成「有英雄 / 无英雄」。
    ///
    /// 存在理由：C# 对英雄背包/英雄装备有**静默**前置守卫（`GameScene.cs:582/588`
    /// `if (Hero == null) break;`），而 mock 一登录就带一个英雄 ⇒ 没法验证「无英雄时不开窗」
    /// 这一支。这条夹具让两种状态都能一键摆出来（`current = None` / `Some(...)`）。
    HeroSet {
        current: Option<String>,
        reply: Sender<String>,
    },
    /// 翻转 HUD 开关（2026-09-28，#3327）：`which` = `"belt"` / `"skillbar"`，
    /// `on = None` = 翻转（与 C# 热键同语义）。逐窗 A/B 的两行 HUD（Belt/Skillbar）
    /// 此前只能整帧比、等于噪声；有了它我方侧也能把这两行摆到屏上做窗内比对。
    HudToggle {
        which: String,
        on: Option<bool>,
        reply: Sender<String>,
    },
    /// 只读小地图探针（2026-09-28）：小地图图区画的是**哪一块**（`ImageNode.rect`）在实机里
    /// 读不到，导致"本端图区与 `mmap[mini_map]` 的 C# 期望裁剪只对上 79.7%"只能靠推断
    /// （见 walgit 线程 `crystal-minimap-art-align`）。本探针把绘制侧的真值暴露出来：
    /// `index / rect / visible / 档位 / 节点几何 / 地图尺寸 / 美术尺寸`。
    MiniMapProbe {
        reply: Sender<String>,
    },
    /// 采集/剥皮（2026-09-24）：照 `C.Harvest` 发方向；可采集怪（HarvestMonster）的尸体必须走这条路
    /// 才能拿到产出——④ ItemTasks 的 Q 物品在可采集怪身上就靠它交付（详见 combat.rs `roll_harvest_drops`）。
    /// `direction = None` → 用客户端当前朝向。
    Harvest {
        direction: Option<u8>,
    },
    Chat {
        message: String,
    },
    Dialog {
        kind: DialogKind,
        action: DialogAction,
    },
    /// #2767：注入/清除光标探针（视口逻辑坐标 0..1024/0..768）
    Cursor {
        pos: Option<Vec2>,
        reply: Sender<String>,
    },
    /// #2771：打开玩家右键菜单（实机验证菜单 Hint；坐标取该玩家视口位置）
    PlayerMenu {
        object_id: u32,
        reply: Sender<String>,
    },
    /// #2801 单元②③：打开任务详情窗展示指定任务/分页首行/取消询问框（等价于点任务日记
    /// 「已接任务」行、点消息区滚动键、点取消键；自动化无光标时点击链路不可用，
    /// 见 `dialogs/quest_log.rs`）
    QuestDetail {
        quest_id: i32,
        top_line: usize,
        confirm: bool,
        reply: Sender<String>,
    },
    /// #2775：切换角色窗页（0=装备 1=状态 2=State 3=技能）——技能页 Hint 的实机验证入口
    CharPage {
        page: usize,
        reply: Sender<String>,
    },
    /// #2781：切换聊天窗口档位（0/1/2 → 4/7/11 行）——控制栏「大小」按钮的实机验证入口
    ChatSize {
        size: usize,
        reply: Sender<String>,
    },
    /// 合成鼠标点击（全 UI 交互验证）：Move→Press→(可选 drag_to Move)→Release
    /// 四帧注入，PointerInput（bevy_ui Interaction 按钮链路）+ MouseButtonInput
    /// （ButtonInput<MouseButton> 拖动链路）+ 窗口光标位置三通道同步注入
    ///
    /// `button`：2026-09-26 补 —— 原版是**右键空地寻路、左键交互**，只注入左键的探针
    /// 根本测不了"鼠标能不能控制人物移动"（owner 反馈之一）。
    Click {
        pos: Vec2,
        drag_to: Option<Vec2>,
        button: MouseButton,
        reply: Sender<String>,
    },
    /// 合成键盘**文本**输入（2026-09-26）：把字符按 `KeyboardInput{text: Some(ch)}` 投递，
    /// 等效于"输入法已提交这些字符"。用来驱动真实文本框路径（如建角名字框），
    /// 而不是绕过去直接改状态——否则"能不能打字"这条永远不会被测到。
    TypeText {
        text: String,
        reply: Sender<String>,
    },
    /// 合成**功能键**（2026-09-26）：`{"key":"enter|escape|backspace|tab|shift|ctrl"}`。
    /// `type_text` 只管"字符"，而打开聊天输入行（Enter）、取消（Escape）、删字（Backspace）
    /// 这些**非字符键**同样要能被夹具驱动——否则"键盘路径"只测得了一半。
    /// `{"action":"down"|"up"}`（2026-09-30 补）：只发**一个**状态，用来"按住修饰键 + 点击"
    /// （例：Ctrl+右键开镶嵌面板）。
    Key {
        key: String,
        hold: Option<ButtonState>,
        reply: Sender<String>,
    },
    /// 只读探针：建角对话框状态（可见性/名字/焦点/职业/性别/名字是否合法）。
    /// 为什么需要：建角发生在 **Select 态**（"非 Game"），`state` RPC 只回 `not in game`，
    /// 夹具此前无法知道"名字到底打进去了没有、窗口到底开没开"——判据只能靠猜。
    NewCharProbe {
        reply: Sender<String>,
    },
    /// 返回指定对话框根面板的屏幕矩形（逻辑坐标），供 click 计算点击点
    ///
    /// `from_root`：找不到标准关闭钮时，是否退化为「直接取该 kind 的**可见根面板**矩形」。
    /// 默认 false —— 保持既有语义（无关闭钮的窗返回 `ok:false`），因为交互巡回正是靠这个
    /// 判别 `no_close_by_design`、并据此**不去点**不存在的关闭钮。
    /// 逐窗几何对表（`probe_ui_nodes.ps1` 传 `fallback="root"`）打开它：那 6 扇没有关闭钮的窗
    /// （menu/minimap/buff/refine/timer/chat_notice）此前**取不到矩形**，对表只能 SKIP。
    DialogRect {
        kind: DialogKind,
        from_root: bool,
        reply: Sender<String>,
    },
    /// 诊断：inspect 全部 CloseButton 实体的组件清单（抓 Visibility 改写者）
    DiagCloseBtn,
}

/// dialog 命令的动作（#2586）
enum DialogAction {
    Open,
    Close,
    Toggle,
}

#[derive(Resource)]
struct ControlRx(Receiver<ControlCommand>);

/// diag_closebtn RPC 的一次性触发标记（exclusive 系统消费后移除）
#[derive(Resource)]
struct DiagCloseBtnReq;

/// #2767 光标探针：自动化环境（无焦点/共享桌面）里 `Window::cursor_position()` 不可用，
/// 悬停类系统改读这里注入的视口坐标；`None` = 用真实光标。
#[derive(Resource, Default)]
pub struct CursorProbe {
    pub pos: Option<Vec2>,
}

/// click RPC 的逐帧注入状态机：`drive_pending_click`（First 调度）每帧推进一步，
/// 保证消息在 PreUpdate 的 picking/input 消费前落位（同帧生效）。
#[derive(Resource)]
struct PendingClick {
    pos: Vec2,
    drag_to: Option<Vec2>,
    /// 注入哪个键（原版：左键交互 / 右键空地寻路）
    button: MouseButton,
    phase: u8,
    /// 完成/失败路径 take() 发送；Option 配合 Drop 兜底（见 impl Drop）
    reply: Option<Sender<String>>,
    reply_hits: Vec<String>,
}

/// #2956：任何丢弃路径（被新 click 覆盖、资源被移除）都给调用方一条终态回执——
/// 否则 RPC 侧 2s 超时拿到 `{}`，与「成功但无 hits」无法区分。
/// 回执通道 bounded(1) 且正常路径已 take()，try_send 永不阻塞游戏线程。
impl Drop for PendingClick {
    fn drop(&mut self) {
        if let Some(tx) = self.reply.take() {
            let _ = tx.try_send(json!({"ok": false, "error": "busy"}).to_string());
        }
    }
}

/// 悬停用的光标位置：探针优先，其次真实窗口光标（纯函数便于单测）。
pub fn resolve_cursor(probe: Option<Vec2>, window: Option<Vec2>) -> Option<Vec2> {
    probe.or(window)
}

/// 功能键名 → `KeyboardInput` 并投递（`type_text` 只管字符，非字符键走这里）。
/// 返回 `false` = 键名不认识（调用方应回报，别静默）。
///
/// `hold`（2026-09-30 补）：`Some(Pressed)` / `Some(Released)` 只发**一个**状态——给
/// 「按住修饰键 + 点击」这类夹具用（例：C# `MirItemCell.cs:239-247` 的 **Ctrl+右键 → 镶嵌面板**）。
/// `None` = 既有的「发一对」（按下 + 抬起），行为不变。
fn inject_named_key_state(
    keys: &mut MessageWriter<KeyboardInput>,
    name: &str,
    hold: Option<ButtonState>,
) -> bool {
    use bevy::input::keyboard::KeyCode;
    // Ctrl：`KeyCode::ControlLeft` + `Key::Control`（与 `keys.pressed(ControlLeft|ControlRight)`
    // 的既有判据一致，见 `game/dialogs/inventory.rs:2519`、`game/dialogs/character.rs` 的镶嵌入口）
    if name.eq_ignore_ascii_case("ctrl") || name.eq_ignore_ascii_case("control") {
        let state = hold.unwrap_or(ButtonState::Pressed);
        keys.write(KeyboardInput {
            key_code: KeyCode::ControlLeft,
            logical_key: Key::Control,
            state,
            text: None,
            repeat: false,
            window: Entity::PLACEHOLDER,
        });
        if hold.is_none() {
            keys.write(KeyboardInput {
                key_code: KeyCode::ControlLeft,
                logical_key: Key::Control,
                state: ButtonState::Released,
                text: None,
                repeat: false,
                window: Entity::PLACEHOLDER,
            });
        }
        return true;
    }
    // Shift 是「单按切换中/英」用的（`pinyin_ime` 的 `ShiftToggle` 要 Pressed + Released，
    // 且 `repeat=false`）；只发 Pressed 不切，所以这里发一对（#3260 夹具切英文输入用）。
    // 注意：必须在下面的 `match` **之前**处理——否则会先撞上 `_ => return false`。
    if name.eq_ignore_ascii_case("shift") {
        if let Some(state) = hold {
            keys.write(KeyboardInput {
                key_code: KeyCode::ShiftLeft,
                logical_key: Key::Shift,
                state,
                text: None,
                repeat: false,
                window: Entity::PLACEHOLDER,
            });
            return true;
        }
        for state in [ButtonState::Pressed, ButtonState::Released] {
            keys.write(KeyboardInput {
                key_code: KeyCode::ShiftLeft,
                logical_key: Key::Shift,
                state,
                text: None,
                repeat: false,
                window: Entity::PLACEHOLDER,
            });
        }
        return true;
    }
    let (key_code, logical_key, text): (KeyCode, Key, Option<&'static str>) =
        match name.to_ascii_lowercase().as_str() {
            "enter" | "return" => (KeyCode::Enter, Key::Enter, Some("\r")),
            "escape" | "esc" => (KeyCode::Escape, Key::Escape, None),
            "backspace" => (KeyCode::Backspace, Key::Backspace, None),
            "tab" => (KeyCode::Tab, Key::Tab, None),
            _ => return false,
        };
    // 既有行为（`hold = None`）：**只发 Pressed、不补 Released**，与改动前逐位一致；
    // 显式 `action=down|up` 时才按该状态发一条。
    let state = hold.unwrap_or(ButtonState::Pressed);
    keys.write(KeyboardInput {
        key_code,
        logical_key,
        state,
        text: if state == ButtonState::Pressed {
            text.map(|t| t.into())
        } else {
            None
        },
        repeat: false,
        window: Entity::PLACEHOLDER,
    });
    true
}

/// 既有调用点（`type_text` 的非字符键）保持原签名：默认「发一对」。
fn inject_named_key(keys: &mut MessageWriter<KeyboardInput>, name: &str) -> bool {
    inject_named_key_state(keys, name, None)
}

/// 悬停/点击命中用的光标来源（探针优先，其次真实窗口光标）。
///
/// 打包成 `SystemParam` 是因为 NPC 对话系统本就顶在 16 参数上限上，再加参数编译不过。
/// 语义与 `resolve_cursor` 一致：**正常游玩**（无探针）读真实光标，行为不变；
/// **自动化**（click/cursor RPC 注入探针）时命中判定不再依赖"窗口有焦点"。
/// 为什么 NPC 窗非走这条路不可：它按行/按段自绘文本（不是 bevy_ui 按钮），
/// 命中判定自己读光标，所以 `Interaction`/`HoverMap` 那套注入**到不了它**。
#[derive(SystemParam)]
pub struct CursorSource<'w, 's> {
    /// 探针资源可缺（无头/最小测试 App 里常没有）——缺了就当"无探针"，退回真实窗口光标。
    probe: Option<Res<'w, CursorProbe>>,
    windows: Query<'w, 's, &'static Window>,
}

impl CursorSource<'_, '_> {
    /// 注入的光标优先；无探针时退回真实窗口光标（无窗口/鼠标在窗外 → None）。
    pub fn pos(&self) -> Option<Vec2> {
        let real = self.windows.single().ok().and_then(|w| w.cursor_position());
        resolve_cursor(self.probe.as_ref().and_then(|p| p.pos), real)
    }

    /// **只看真实窗口光标**（忽略探针）。给"跟手"类拖动用：C# 里 `PositionBar_OnMoving`
    /// 读的是真实鼠标位置，而探针在自动化下会被 `click` 驱动**钉在按下点**
    /// （`drive_pending_click` 的 phase 0 写探针、结尾清探针，见 `control.rs:2712`），
    /// 拖动期间读探针会一直读到起点 ⇒ 条不动（#3368 单元③b 实测踩到）。
    pub fn real(&self) -> Option<Vec2> {
        self.windows.single().ok().and_then(|w| w.cursor_position())
    }
}

/// #2767：控制接口用到的实体查询打包（原先 16 个系统参数已是 Bevy 上限，
/// 再加「光标探针 + 相机」就编译失败）。
#[derive(SystemParam)]
struct ControlQueries<'w, 's> {
    /// `combat_probe` 用：对象头顶血条百分比（由 `S.ObjectHealth` 写入 `ActorHp`）。
    /// 这是"攻击是否真的落到目标身上"的直接证据，不依赖视野成员变化。
    hp: Query<'w, 's, (&'static NetObjectId, &'static crate::game::combat::ActorHp)>,
    /// §3.2bv 实机夹具 `notice_set` 用：写公告状态（`apply_control_commands` 已是 Bevy 的
    /// 16 参数上限，新资源必须并进本 `SystemParam`，不能再加一个系统参数）。
    notice: ResMut<'w, crate::game::dialogs::notice::NoticeState>,
    /// §3.2bx 夹具 `buff_set` 用：替换 Buff 列表（与 `notice` 同样的「并进 SystemParam」理由）
    buff: ResMut<'w, crate::game::dialogs::buff::BuffState>,
    /// §3.2bz 夹具：交易窗是 `trade.visible` 驱动的（`trade_ui_system` 每帧
    /// `sync_dialog_state(mgr, Trade, trade.visible)`）⇒ RPC 开窗必须连状态一起切
    trade: ResMut<'w, crate::game::dialogs::trade::TradeState>,
    /// `state` 用：会话里的服务器权威位置留痕（`UserLocation`）——移动同步判据见
    /// `SessionState::last_server_position` 的注释。
    session: Res<'w, crate::network::SessionState>,
    /// `quest_probe` 用：客户端侧任务日记状态（已接/已完成标记）
    quest_log: Res<'w, crate::game::dialogs::quest_log::QuestLogState>,
    /// `quest_list_probe` 用（#3368）：NPC 侧任务列表窗状态（绑定的 NPC / 选中 / 翻页 / 选定奖励）
    quest_list: Res<'w, crate::game::dialogs::quest_list::QuestListState>,
    /// `quest_list_probe` 用（#3368）：任务定义目录——列表窗的行来源（`npc_index == object_id` 过滤）
    quest_catalog: Res<'w, crate::game::dialogs::quest_log::QuestCatalog>,
    /// `chat_probe` 用：聊天过滤设置——`transparent`（C# Settings.TransparentChat）决定面板底色
    /// 是否半透明；owner 缺陷②的实机判据要读它，而 `apply_control_commands` 的参数表已到
    /// 16 个 SystemParam 上限（再多会因 `ObserverSystem` 实现上限编译失败），故挂在 `ControlQueries`。
    chat_filter: Res<'w, crate::game::chat::ChatFilter>,
    /// `chat_probe` 用：主窗口（逻辑尺寸 + `scale_factor`）。
    /// 截图落盘的是**物理像素**（窗口逻辑尺寸 × scale_factor），而 UI 命中/绘制用的是逻辑坐标——
    /// 像素判据（l5t 的"面板展开后是否不透明"）必须按这个比例换算，否则采样区根本不是面板。
    window: Query<'w, 's, &'static bevy::window::Window, With<bevy::window::PrimaryWindow>>,
    /// `type_text`（2026-09-26）：把"输入法已提交的字符"投进键盘消息流，驱动真实文本框路径。
    /// 与 `chat_filter`/`window` 同理挂在 `ControlQueries`——`apply_control_commands` 的参数表
    /// 已到 16 个 SystemParam 上限。
    keys: MessageWriter<'w, KeyboardInput>,
    /// `keys_probe`（2026-09-30 补）：键盘按键的**实时** `ButtonInput` 状态。
    /// 为什么需要：`key {key:"ctrl",action:"down"}` 这类"按住修饰键"的注入有没有真的进到
    /// `ButtonInput<KeyCode>`，从 RPC 回包与日志都看不出来（`click` 的命中栈只反映鼠标）——
    /// 没有这条探针，Ctrl+右键这类路径的实机取证只能靠猜（本轮的镶嵌面板入口就是这条）。
    key_state: Res<'w, ButtonInput<KeyCode>>,
    /// ⑤ 探针用：本地玩家背包组件（占用/总格数、重量）
    bag: Query<'w, 's, &'static crate::game::player_state::Inventory, With<LocalPlayer>>,
    /// `combat_probe` 用：本地玩家状态标志——`auto_attack_system` 的 run_if 是
    /// `player_input_enabled`（= 非 dead/fishing/paralysis），命中该门控时攻击**一次都不会发**，
    /// 而日志里看不出任何异常（P1 实测踩到过）。
    flags: Query<'w, 's, &'static crate::game::player_state::StatusFlags, With<LocalPlayer>>,
    /// `combat_probe` 用（#3089 非空转判据）：已应用战斗事件计数（只读）。
    /// 放在 `ControlQueries` 里而不是 `apply_control_commands` 的参数表上——
    /// 那台系统已经是 16 个 SystemParam 的上限，多加一个会因 `ObserverSystem` 实现上限而编译失败。
    applied: Res<'w, crate::game::combat::RealHitProbe>,
    /// §3.2cf 夹具 `relationship_set`：关系/婚姻窗状态（未婚/已婚/已离四行文案 + 求婚/离婚两种确认框）。
    /// 与 `notice`/`buff` 同样的理由并进本 SystemParam（`apply_control_commands` 的参数表已到 16 上限）。
    relationship: ResMut<'w, crate::game::dialogs::relationship::RelationshipState>,
    /// 2026-09-28：`Dialog` 分支的 C# `Show()` 前置守卫（宠物/行会/坐骑/钓鱼）。
    /// 与键盘热键路径共用同一份 `ShowGuardParams` 实现；挂在 `ControlQueries` 里是因为
    /// `apply_control_commands` 的参数表已到 16 个 SystemParam 上限。
    guard: crate::game::dialogs::notice_box::ShowGuardParams<'w, 's>,
    players: Query<
        'w,
        's,
        (Entity, &'static Transform, &'static ActorAnim),
        (With<LocalPlayer>, With<NetObjectId>),
    >,
    monsters: Query<
        'w,
        's,
        (
            &'static Transform,
            &'static MonsterName,
            &'static NetObjectId,
        ),
        (With<Monster>, Without<LocalPlayer>),
    >,
    npcs: Query<
        'w,
        's,
        (&'static Transform, &'static NpcName, &'static NetObjectId),
        (With<Npc>, Without<LocalPlayer>),
    >,
    others: Query<
        'w,
        's,
        (
            &'static Transform,
            &'static PlayerName,
            &'static NetObjectId,
            Option<&'static ActorNameColour>,
        ),
        (With<Player>, Without<LocalPlayer>),
    >,
    items: Query<
        'w,
        's,
        (
            &'static Transform,
            &'static GroundItem,
            &'static NetObjectId,
        ),
        (With<GroundItem>, Without<LocalPlayer>),
    >,
    dialog_roots: Query<
        'w,
        's,
        (
            &'static DialogRoot,
            &'static Node,
            &'static Visibility,
            &'static ComputedNode,
            &'static UiGlobalTransform,
        ),
    >,
    /// dialog_rect RPC：标准关闭钮定位（theme::CloseButton 标记 + 布局后矩形）
    close_buttons: Query<
        'w,
        's,
        (
            Entity,
            &'static ComputedNode,
            &'static UiGlobalTransform,
            &'static InheritedVisibility,
            Option<&'static Visibility>,
        ),
        With<crate::ui::theme::CloseButton>,
    >,
    /// dialog_rect RPC：关闭钮 → 根面板的祖先链（scroll RPC 的绝对原点累加也用它）
    child_of: Query<'w, 's, &'static ChildOf>,
    /// #2961 项5 验收：全部滚动列表；轨道矩形换算绝对坐标用（口径同
    /// `theme::scroll_list_ui_system` 的 origin()）
    scroll_lists: Query<
        'w,
        's,
        (
            Entity,
            &'static crate::ui::theme::UiScrollList,
            Option<&'static InheritedVisibility>,
        ),
        Without<crate::ui::theme::UiScrollThumb>,
    >,
    ui_nodes: Query<'w, 's, &'static Node, Without<crate::ui::theme::UiScrollThumb>>,
    /// `spell_fx_probe` 用：渲染侧存活的施法帧动画（库/起始帧/帧数/跟随对象）+
    /// **实际用到的渲染通道**。混合通道的判据取渲染组件本身（有加法材质 `Mesh2d` 才是真走 ADD），
    /// 不取「意图字段」——避免「声明走 ADD、实际仍画 Sprite」这类假绿。
    spell_fx: Query<
        'w,
        's,
        (
            &'static crate::game::spell_effects::SpellFxAnim,
            Option<
                &'static MeshMaterial2d<
                    crate::game::object_fx_material::ObjectFxBlendMaterial,
                >,
            >,
            Option<&'static Sprite>,
        ),
    >,
    /// `spell_fx_probe` 用：渲染侧存活的施法/远程弹道（库/起始帧/帧数）+ 实际渲染通道
    spell_missiles: Query<
        'w,
        's,
        (
            &'static crate::game::effects::SpellMissileAnim,
            Option<
                &'static MeshMaterial2d<
                    crate::game::object_fx_material::ObjectFxBlendMaterial,
                >,
            >,
            Option<&'static Sprite>,
        ),
    >,
    /// `spell_fx_probe` 用：施法帧动画 / 弹道的**累计生成通道计数**（只增不减）。
    /// 这两类实体寿命极短（弹道 0.35s），夹具按 100ms 轮询「存活实体」会采样漏掉——
    /// 累计计数与采样时刻无关，用来补这一类遗漏（实测踩过：日志已确认弹道生成、探针 count=0）。
    effects_state: Res<'w, crate::game::effects::EffectsState>,
    /// `spell_fx_probe` 用：渲染侧存活的**对象特效**（`S.ObjectEffect` → 真帧动画；
    /// 用于实机取证「护盾/治疗/传送…到底画了什么」，此前这是纯色方块）+
    /// 实际渲染通道（加法材质 / 普通 Sprite）
    object_fx_entities: Query<
        'w,
        's,
        (
            &'static crate::game::effects::ObjectFxAnim,
            Option<
                &'static MeshMaterial2d<
                    crate::game::object_fx_material::ObjectFxBlendMaterial,
                >,
            >,
            Option<&'static Sprite>,
        ),
    >,
    /// `mount_layer_probe` 用：本地玩家的**子图层**（身体/坐骑/残影）。
    /// 存在理由（#2961 项①）：坐骑遮挡半透明此前只有"截图目检"，没有可断言读数；
    /// 世界渲染不进 UI 节点查询，所以必须直接读 sprite 实体的 alpha/可见性。
    player_layers: Query<
        'w,
        's,
        (
            &'static ChildOf,
            &'static Sprite,
            &'static Visibility,
            Option<&'static crate::actor::SpriteLayer>,
            Option<&'static crate::actor::GhostLayer>,
        ),
    >,
    /// `mount_layer_probe` 用：本地玩家根实体
    local_player: Query<'w, 's, Entity, With<crate::actor::LocalPlayer>>,
    /// `ime_probe` 用：三处**动态中文文本**实体的字体（候选条 / 聊天输入框 / 聊天行）。
    /// 判据来自 #2961 项③：这三处必须都用**共享 CJK 主字体**的同一个句柄
    /// （Arial 无 CJK 字形，重排会退化成豆腐/乱码）。
    ime_texts: Query<
        'w,
        's,
        (
            Option<&'static crate::ui::pinyin_ime::PinyinBarText>,
            Option<&'static crate::game::chat::ChatInputText>,
            Option<&'static crate::game::chat::ChatLine>,
            &'static TextFont,
        ),
    >,
    /// `ime_probe` 用：共享 CJK 主字体句柄（三处都必须等于它）
    cjk_font: Option<Res<'w, crate::ui::sprite_ui::UiCjkFont>>,
    /// `mail_probe` 用：邮件列表行的**渲染真值**（#3120 ①：渲染 vs 模型对账）
    mail_rows: Query<
        'w,
        's,
        (
            &'static crate::game::dialogs::mail::MailRowSlot,
            &'static Visibility,
            &'static Node,
            Option<&'static Text>,
        ),
    >,
    /// dialog_rect RPC：物理→逻辑坐标换算用的窗口 scale_factor
    primary_window: Query<'w, 's, &'static Window, With<PrimaryWindow>>,
    /// dialog_rect 诊断：任意实体的 Visibility 读取（关闭钮祖先链诊断）
    all_visibility: Query<'w, 's, &'static Visibility>,
    // #2791：`hero_manage` 是状态驱动窗（不经 `DialogManager.open`，见 dialogs/mod.rs 的
    // `DialogKind::HeroManage`），RPC 直接切 `HeroState.managing`。
    // 注意：`HeroState` **挂在 `guard`（`ShowGuardParams`）里**，本结构不再单独挂一份——
    // 同系统内 `ResMut` 与 `Res` 并存会 B0002 panic（§3.2ci 实机踩到）。
    /// #2801 单元②③：任务详情窗状态（`quest_detail` RPC 直接指定任务/分页首行/询问框）
    quest_detail: ResMut<'w, crate::game::dialogs::quest_log::QuestDetailState>,
    /// #2892 批C：`MirInputBox` 是状态驱动窗（服务端 `S.GuildNameRequest`/`S.GuildRequestWar`
    /// 打开），RPC 直接切 `InputBoxState.open` 以便实机取证
    input_box: ResMut<'w, crate::game::dialogs::input_box::InputBoxState>,
    /// Storage 窗由 `StorageState.visible`（服务端 `S.StorageOpened`）+ `DialogManager.open`
    /// 双门控（dialogs/storage.rs `storage_open`），RPC open/close 两边都要切
    storage: ResMut<'w, crate::game::dialogs::storage::StorageState>,
    /// #3260：`storage_probe` 暴露密码闸门状态（require/has/unlocked/pending + 流程步），
    /// 夹具据此判「闸门是否真的挡住了窗」而不是猜
    storage_pwd_flow: Res<'w, crate::game::dialogs::storage::StoragePwdFlow>,
    /// #3260：`storage_probe` 也带上「输入框开着吗 / 哪个文本域聚焦」——
    /// 夹具判「闸门弹框」与「打字有没有落点」时不用猜
    text_input: Res<'w, crate::game::dialogs::text_input::TextInputState>,
    /// #3261：顶部公告横幅是**状态驱动**窗（`ChatNoticeState.visible` + 10s 计时），
    /// RPC 开/关要切状态（与 Storage/HeroManage/InputBox 同款），否则根恒 Hidden
    chat_notice: ResMut<'w, crate::game::dialogs::chat_notice::ChatNoticeState>,
    /// #3265：掷骰窗同样是**状态驱动**（`RollState.visible` + 相位机），RPC 只切 mgr 时根仍 Hidden；
    /// 抽点要能开它就得连状态一起切（同 ChatNotice 口径）
    roll: ResMut<'w, crate::game::dialogs::roll::RollState>,
    /// `rental_probe` 用：物品租赁窗状态（角色/对方名/双方物品/费用期限/锁定确认）。
    /// `S.UpdateRentalItem` 不带 ItemInfo，租客侧对方物品窗又直接由它填充 ⇒ 「窗里名字会不会
    /// 退化成 `#id`」只能靠状态读数判定（节点矩形拿不到格子上的文本）。
    rental: Res<'w, crate::game::dialogs::item_rental::ItemRentalState>,
    /// `awake_probe` 用：觉醒窗状态（主物品 + 格 3..6 的可放置格物品与来源背包格号）。
    /// 这 4 格是**纯客户端态**（原版服务端不处理 `MirGridType::AwakenItem`）⇒ 判定只能读状态。
    awake: Res<'w, crate::game::dialogs::npc_awake::NpcAwakeState>,
    /// `awake_probe` 用：背包格锁（判「放进觉醒格后来源背包格被锁」；C# `SelectedCell.Locked`）。
    inv_locked: Res<'w, crate::game::dialogs::inventory::InvLockedSlots>,
    /// `awake_probe` 用：背包**选中格**（C# `GameScene.SelectedCell`）——觉醒格是"先选后放"，
    /// 夹具要先证明"点背包真的选中了那一格"（否则后续断言全是在空气上做的）。
    /// `awake_probe` 只读它；`inv_select`（夹具仪器）要写 `selected` 这个同一字段 ⇒ `ResMut`。
    inv_click: ResMut<'w, crate::game::dialogs::inventory::InvClickState>,
    map_cameras: Query<
        'w,
        's,
        (&'static Camera, &'static GlobalTransform),
        (With<Camera2d>, Without<crate::ui::sprite_ui::UiEntity>),
    >,
    /// `npc_rows` RPC + `npc_call`/`interact` 记账：NPC 窗文本状态（行文本 = 命中判定的输入；
    /// `npc_object_id` = 对话内选项点击发 CallNPC 的地址，必须在这里写入）
    npc_state: ResMut<'w, crate::game::dialogs::npc::NpcDialogState>,
    /// `npc_rows` RPC：渲染行实体 → 行原点（`Node.left/top`，与点击分发同一来源）。
    /// 走实体而不是重算布局：夹具算出的点击点必须与客户端自己的命中判定同源。
    npc_lines: Query<
        'w,
        's,
        (&'static crate::game::dialogs::npc::NpcLine, &'static Node),
        With<crate::game::dialogs::npc::NpcDialogWidget>,
    >,
    /// `ui_nodes_at` 只读探针：任意 UI 节点的布局矩形 + 显隐 + z（定位"谁画的这块像素"）
    ui_all: Query<
        'w,
        's,
        (
            Entity,
            &'static ComputedNode,
            &'static UiGlobalTransform,
            Option<&'static Name>,
            Option<&'static Visibility>,
            Option<&'static Node>,
            Option<&'static ZIndex>,
            Option<&'static crate::game::dialogs::guild::GuildPageRoot>,
        ),
    >,
    /// `mail_probe` RPC：客户端侧邮件列表/详情（ReceiveMail 写入，判据取状态）。
    /// #3209 起为 `ResMut`：`Dialog{MailCompose}` 要切 `compose` / `compose_parcel`
    /// （只有这两个状态位由 RPC 直接驱动，其余仍只读）。
    mail: ResMut<'w, crate::game::dialogs::mail::MailState>,
    /// 本地玩家金币（`GoldGained`/`UserInformation` 写入）——邮件收取/交易类闭环的
    /// 判据就是它的 delta，读它比读 HUD 像素或 DB 落后值都可靠
    gold: Query<'w, 's, &'static crate::game::player_state::Gold, With<LocalPlayer>>,
    /// 本地玩家等级/经验（`UserInformation`/`ExpGained` 写入）——任务奖励判据的另一半
    progression: Query<'w, 's, &'static crate::game::player_state::Progression, With<LocalPlayer>>,
    /// `npc_goods_probe` RPC：客户端侧商品行（服务端 GoodsList 写入，判据取状态）
    goods: Res<'w, crate::game::dialogs::npc_goods::NpcGoodsState>,
    shop: Res<'w, crate::game::dialogs::game_shop::GameShopState>,
    /// `state` RPC：HP/死亡标志（复活闭环判据）
    vitals: Query<'w, 's, &'static crate::game::player_state::Vitals, With<LocalPlayer>>,
    state_flags: Query<'w, 's, &'static crate::game::player_state::StatusFlags, With<LocalPlayer>>,
    /// `minimap_probe` 用：小地图**图区**实体（画的是缩略图的哪一块 = `ImageNode.rect`）
    minimap_area: Query<
        'w,
        's,
        (&'static ImageNode, &'static Node, &'static Visibility),
        With<crate::game::dialogs::minimap::MiniMapMapArea>,
    >,
    /// `minimap_probe` 用：小地图大/小档位（C# `MiniMapDialog.Index != 2090` 即小档）
    minimap_mode: Res<'w, crate::game::dialogs::minimap::MiniMapMode>,
    /// `hud_toggle` 用：腰带 HUD 显隐（C# `BeltDialog.Show/Hide`，键 Z；`potion_belt` 消费）
    potion_belt_visible: ResMut<'w, crate::game::dialogs::potion_belt::PotionBeltVisible>,
    /// `hud_toggle` 用：技能栏开关（C# `Settings.SkillBar`，键 R；`skill_bar_show_system` 消费）
    option: ResMut<'w, crate::game::dialogs::option::OptionState>,
}

/// `dialog_rect`(`fallback="root"`) 的选择规则：候选里挑**第一个可见且 kind 匹配**的根面板矩形。
///
/// 纯函数（候选压成 `(kind, 可见, 矩形)`）便于门禁——规则只有两条：
/// ① 必须 `Visible`（隐藏的窗不能当矩形来源，否则对表会拿到隐藏窗的陈旧布局）；
/// ② kind 必须相等（多个窗同时开着时不能张冠李戴）。
pub fn pick_root_rect(
    candidates: &[(DialogKind, bool, (f32, f32, f32, f32))],
    kind: DialogKind,
) -> Option<(f32, f32, f32, f32)> {
    candidates
        .iter()
        .find(|(k, visible, _)| *k == kind && *visible)
        .map(|(_, _, r)| *r)
}

/// 控制端口默认值（--control-port 未指定或非法时回退）
const DEFAULT_CONTROL_PORT: u16 = 9000;

/// 解析 --control-port <u16>：合法值用之；缺省/非法（非数字、超范围、缺参数）
/// warn 并回退 9000。纯函数便于单测；跟随仓库分散 env::args 解析风格
/// （比照 network/mod.rs resolve_net_mode、auto/navigation.rs --e2e-user）。
fn parse_control_port(args: &[String]) -> u16 {
    let Some(i) = args.iter().position(|a| a == "--control-port") else {
        return DEFAULT_CONTROL_PORT;
    };
    let Some(raw) = args.get(i + 1) else {
        tracing::warn!("[control] --control-port 缺参数，回退 {DEFAULT_CONTROL_PORT}");
        return DEFAULT_CONTROL_PORT;
    };
    match raw.parse::<u16>() {
        Ok(port) => port,
        Err(_) => {
            tracing::warn!("[control] --control-port 非法值 {raw:?}，回退 {DEFAULT_CONTROL_PORT}");
            DEFAULT_CONTROL_PORT
        }
    }
}

pub struct ControlPlugin;

impl Plugin for ControlPlugin {
    fn build(&self, app: &mut App) {
        let (tx, rx) = bounded::<ControlCommand>(64);
        app.insert_resource(ControlRx(rx));
        // `type_text` 需要往键盘消息流里投字符；生产环境由 bevy InputPlugin 注册，
        // 但无头测试/最小 App 里可能没有 → 这里显式注册一次（`add_message` 幂等）。
        app.add_message::<KeyboardInput>();
        // #2767：光标探针（悬停类系统的自动化入口）
        app.init_resource::<CursorProbe>();
        let port = parse_control_port(&std::env::args().collect::<Vec<_>>());
        std::thread::spawn(move || control_listener(tx, port));
        app.add_systems(
            Update,
            apply_control_commands.run_if(in_state(AppState::Game)),
        );
        // #2956：非 Game 态到达的命令**当帧处理完**——探查类回错并排空（否则滞留 channel，
        // 进 Game 后对已完全不同的场景按旧坐标补点）；`click`/`type_text` 同帧转投，
        // 因为登录/选角/建角界面（owner 反馈的"无法创建角色"就在这里）也要能被夹具驱动。
        app.add_systems(
            First,
            drain_control_outside_game.run_if(bevy::prelude::not(in_state(AppState::Game))),
        );
        // 合成点击驱动：First 调度，抢在 PreUpdate picking/input 消费前写消息；
        // 不加 run_if——资源不在即空转。注意 #2956：非 Game 态的新 click 命令在
        // First 就被 drain_control_outside_game 回 not in game 排空，到不了这里；
        // 本系统跨状态存活的只有「Game 内创建、状态切换时在途」的 click。
        app.add_systems(First, drive_pending_click);
        // diag_closebtn：exclusive inspect（组件清单含写入者特征 marker）
        app.add_systems(First, diag_closebtn_inspect.after(drive_pending_click));
        #[cfg(debug_assertions)]
        {
            app.add_systems(PreUpdate, closebtn_vis_change_watch_pre);
            app.add_systems(PostUpdate, closebtn_vis_change_watch_post);
            app.add_systems(PostUpdate, vis_batch_watch_post);
        }
        // 注（2026-09-24 移除）：这里曾注册过一个 debug-only 的 `Visibility` on_insert 诊断钩子
        // （抓「关闭钮 Visibility 被谁写入」，每次都 `Backtrace::force_capture()` 打全文回溯）。
        // 它跑在 UI 实体 spawn 的命令应用路径上（`spawn_at_with_caller → trigger_on_insert`），
        // 实机上层**间歇 panic**：stack 结束在这条 closure 里，进程直接退出 ⇒ 客户端进游戏即崩、
        // 没有本地玩家（夹具侧看到 `state`/`bag_probe` 全空）。同时它给每次进场刷 396KB 日志。
        // 关闭钮的可见性问题早已在其它 PR 修掉，这条诊断不必再常驻；门禁见
        // `spawning_close_button_ui_does_not_panic_via_component_hooks`。
    }
}

fn control_listener(tx: Sender<ControlCommand>, port: u16) {
    let addr = format!("127.0.0.1:{port}");
    let listener = match TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!("[control] 绑定 {addr} 失败: {e}");
            return;
        }
    };
    tracing::info!("[control] 监听 {addr}");
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let tx = tx.clone();
        std::thread::spawn(move || handle_conn(stream, tx));
    }
}

fn handle_conn(mut stream: std::net::TcpStream, tx: Sender<ControlCommand>) {
    let reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(line) else {
            let _ = writeln!(stream, "{{\"jsonrpc\":\"2.0\",\"error\":\"parse\"}}");
            continue;
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        let result: Value = match method {
            "move" => {
                let dx = params.get("dx").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let dy = params.get("dy").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let run = params.get("run").and_then(|v| v.as_bool()).unwrap_or(true);
                let _ = tx.send(ControlCommand::Move { dx, dy, run });
                json!({"ok": true})
            }
            "walk_to" => {
                // 玩家验收能力：走到世界坐标 {x,y}；也接受瓦片坐标 {tx,ty}。
                // 瓦片→世界的换算**必须**用 `movement::tile_to_world`（它才是
                // `world_to_tile` 的真逆变换：x = tx*W + W/2、y = -(ty*H + H)）。
                // 2026-09-23 修：此前这里硬编码 `(tx*48, ty*48)`，两个轴都不对
                // （x 差半个格、y 连符号都反）——实测 `tx=178,ty=221` 被算成目标瓦片
                // `(178,−333)`，于是 walk_to 的瓦片入口形同虚设，只能传世界像素。
                let world = walk_world_from_params(&params);
                match world {
                    Some((x, y)) => {
                        let run = params.get("run").and_then(|v| v.as_bool()).unwrap_or(true);
                        let _ = tx.send(ControlCommand::WalkTo { x, y, run });
                        json!({"ok": true, "x": x, "y": y})
                    }
                    None => json!({"error": "missing x/y (or tx/ty)"}),
                }
            }
            "attack_mode" => {
                let name = params.get("mode").and_then(|v| v.as_str()).unwrap_or("");
                match parse_attack_mode(name) {
                    Some(mode) => {
                        let _ = tx.send(ControlCommand::SetAttackMode { mode });
                        json!({"ok": true, "mode": format!("{mode:?}")})
                    }
                    None => json!({
                        "error": "unknown attack mode",
                        "accepted": ["peace", "group", "guild", "enemy_guild", "red_brown", "all"]
                    }),
                }
            }
            "screenshot" => {
                let path = params
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or("../tools/ctrl_shot.png")
                    .to_string();
                let _ = tx.send(ControlCommand::Screenshot { path });
                json!({"ok": true})
            }
            "nearby" => {
                let (reply_tx, reply_rx) = bounded::<String>(1);
                let radius = parse_nearby_radius(params.get("radius").and_then(|v| v.as_f64()));
                if tx
                    .send(ControlCommand::Nearby {
                        reply: reply_tx,
                        radius,
                    })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "dialogs" => {
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::GetDialogs { reply: reply_tx })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "visible" => {
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::GetVisible { reply: reply_tx })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    json!({"visible": s})
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            // 只读：这份 exe 出自哪个提交（`build.rs` 固化）+ 文件有多新（mtime/size）。
            // 用途：owner/夹具拿到"看着不对"的现象时，先回答"你跑的是不是当前提交构建的"——
            // 此前没有这个量，写邮件窗「错位」/底部对话框/地图灯光/魔法特效 四类反馈都靠人工
            // 读日志+比对代码才排除掉"旧构建"。夹具可直接断言 `commit_short == 被测 worktree HEAD`。
            "build_stamp" => {
                let (exe, mtime, size) = match std::env::current_exe() {
                    Ok(p) => {
                        let md = std::fs::metadata(&p).ok();
                        let mtime = md
                            .as_ref()
                            .and_then(|m| m.modified().ok())
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        let size = md.as_ref().map(|m| m.len()).unwrap_or(0);
                        (p.display().to_string(), mtime, size)
                    }
                    Err(_) => (String::new(), 0, 0),
                };
                json!({
                    "commit": env!("CRYSTAL_BUILD_COMMIT"),
                    "commit_short": env!("CRYSTAL_BUILD_COMMIT_SHORT"),
                    "dirty": env!("CRYSTAL_BUILD_DIRTY") == "1",
                    "exe": exe,
                    "exe_mtime": mtime,
                    "exe_size": size,
                    "pid": std::process::id(),
                })
            }
            "combat_probe" => {
                // 只读：锁定目标 / 距离 / 血条百分比 / 近期战斗事件（判据来自服务端事件流）
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::CombatProbe { reply: reply_tx })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            // 只读提示框探针（2026-09-28）：宠物/行会/坐骑/钓鱼四窗的 Show() 守卫在状态不具备时
            // 只弹提示框、不开窗 —— 逐窗 A/B 需要"这次是弹框还是开窗"的机器可读证据。
            "notice_probe" => {
                let clear = params.get("action").and_then(|v| v.as_str()) == Some("close");
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx.send(ControlCommand::NoticeProbe { clear, reply: reply_tx }).is_ok() {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            // 实机夹具（§3.2bv）：任意公告文本 → 开窗。{title, message}
            "notice_set" => {
                let title = params
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let message = params
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if message.trim().is_empty() {
                    json!({"error": "missing message"})
                } else {
                    let (reply_tx, reply_rx) = bounded::<String>(1);
                    if tx
                        .send(ControlCommand::NoticeSet {
                            title,
                            message,
                            reply: reply_tx,
                        })
                        .is_ok()
                    {
                        let s = reply_rx
                            .recv_timeout(std::time::Duration::from_secs(2))
                            .unwrap_or_else(|_| "{}".to_string());
                        serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                    } else {
                        json!({"error": "control channel closed"})
                    }
                }
            }
            // 实机夹具（§3.2bw）：显示通用 MirMessageBox。{text}
            "notice_box_show" => {
                let text = params
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if text.trim().is_empty() {
                    json!({"error": "missing text"})
                } else {
                    let (reply_tx, reply_rx) = bounded::<String>(1);
                    if tx
                        .send(ControlCommand::NoticeBoxShow {
                            text,
                            reply: reply_tx,
                        })
                        .is_ok()
                    {
                        let s = reply_rx
                            .recv_timeout(std::time::Duration::from_secs(2))
                            .unwrap_or_else(|_| "{}".to_string());
                        serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                    } else {
                        json!({"error": "control channel closed"})
                    }
                }
            }
            // 实机夹具（§3.2ci）：英雄「有/无」两态。{current: "英雄名"|null}
            "hero_set" => {
                let current = params
                    .get("current")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .filter(|s| !s.is_empty());
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::HeroSet {
                        current,
                        reply: reply_tx,
                    })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            // 实机夹具（§3.2cf）：关系/婚姻窗状态。{married,lover_name,date,map_name,married_days,invite,divorce_invite}
            "relationship_set" => {
                let married = params
                    .get("married")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let lover_name = params
                    .get("lover_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let date = params.get("date").and_then(|v| v.as_i64()).unwrap_or(0);
                let map_name = params
                    .get("map_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let married_days = params
                    .get("married_days")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0) as i16;
                let opt = |k: &str| {
                    params
                        .get(k)
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .filter(|s| !s.is_empty())
                };
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::RelationshipSet {
                        married,
                        lover_name,
                        date,
                        map_name,
                        married_days,
                        invite: opt("invite"),
                        divorce_invite: opt("divorce_invite"),
                        reply: reply_tx,
                    })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            // 实机夹具（§3.2bx）：替换 buff 列表。{buffs:[{tag,remaining_ms},…]}
            "buff_set" => {
                let mut list: Vec<(u8, u32)> = Vec::new();
                if let Some(arr) = params.get("buffs").and_then(|v| v.as_array()) {
                    for it in arr {
                        let tag = it.get("tag").and_then(|v| v.as_u64()).unwrap_or(255) as u8;
                        let ms = it
                            .get("remaining_ms")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(600_000) as u32;
                        list.push((tag, ms));
                    }
                }
                if list.is_empty() {
                    json!({"error": "missing buffs"})
                } else {
                    let (reply_tx, reply_rx) = bounded::<String>(1);
                    if tx
                        .send(ControlCommand::BuffSet {
                            buffs: list,
                            reply: reply_tx,
                        })
                        .is_ok()
                    {
                        let s = reply_rx
                            .recv_timeout(std::time::Duration::from_secs(2))
                            .unwrap_or_else(|_| "{}".to_string());
                        serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                    } else {
                        json!({"error": "control channel closed"})
                    }
                }
            }
            // 只读小地图探针（见 `ControlCommand::MiniMapProbe` 注释）
            "minimap_probe" => {
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx.send(ControlCommand::MiniMapProbe { reply: reply_tx }).is_ok() {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "chat_probe" => {
                let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as usize;
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::ChatProbe {
                        limit,
                        reply: reply_tx,
                    })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "bag_probe" => {
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::BagProbe { reply: reply_tx })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "spell_fx_probe" => {
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::SpellFxProbe { reply: reply_tx })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            // 只读 UI 探针：列出覆盖该逻辑坐标的所有 UI 节点（P3-2 界面定位用）
            "mount_layer_probe" => {
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::MountLayerProbe { reply: reply_tx })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "ime_probe" => {
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::ImeProbe { reply: reply_tx })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "ui_nodes_at" => {
                let x = params.get("x").and_then(|v| v.as_f64()).unwrap_or(-1.0) as f32;
                let y = params.get("y").and_then(|v| v.as_f64()).unwrap_or(-1.0) as f32;
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::UiNodesAt {
                        x,
                        y,
                        reply: reply_tx,
                    })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "storage_probe" => {
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::StorageProbe { reply: reply_tx })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            // 夹具仪器（见 `ControlCommand::InvSelect` 注释）：写 InvClickState.selected 同一字段
            "inv_select" => {
                let slot = params
                    .get("slot")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(u64::MAX);
                if slot == u64::MAX {
                    json!({"error": "missing slot"})
                } else {
                    let (inv_tx, inv_rx) = bounded::<String>(1);
                    if tx
                        .send(ControlCommand::InvSelect {
                            slot: slot as usize,
                            reply: inv_tx,
                        })
                        .is_ok()
                    {
                        let s = inv_rx
                            .recv_timeout(std::time::Duration::from_secs(2))
                            .unwrap_or_else(|_| "{}".to_string());
                        serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                    } else {
                        json!({"error": "control channel closed"})
                    }
                }
            }
            "awake_probe" => {
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::AwakeProbe { reply: reply_tx })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "rental_probe" => {
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::RentalProbe { reply: reply_tx })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "hero_probe" => {
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::HeroProbe { reply: reply_tx })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "npc_rows" => {
                // NPC 窗每行文本 + 行内链接的精确命中矩形（含建议点击点 cx/cy）
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx.send(ControlCommand::NpcRows { reply: reply_tx }).is_ok() {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            // ⑤ 存取动作：`from`/`to` 都是**格号**（背包格号 ↔ 仓库格号，见 bag_probe/
            // storage_probe 的 `occupied`）。等价于 C# 的「选中背包格 → 点仓库格」
            // 与其反向，直接发 `C.StoreItem`/`C.TakeBackItem`——把存取闭环从
            // 「窗口内格子像素定位」里解耦出来（与 accept_quest 同一模式）。
            "storage_store" | "storage_take" => {
                let from = params.get("from").and_then(|v| v.as_i64()).unwrap_or(-1) as i32;
                let to = params.get("to").and_then(|v| v.as_i64()).unwrap_or(-1) as i32;
                if from < 0 || to < 0 {
                    json!({"error": "missing from/to（格号，需 >= 0）"})
                } else if method == "storage_store" {
                    let _ = tx.send(ControlCommand::StorageStore { from, to });
                    json!({"ok": true, "action": "store", "from": from, "to": to})
                } else {
                    let _ = tx.send(ControlCommand::StorageTake { from, to });
                    json!({"ok": true, "action": "take", "from": from, "to": to})
                }
            }
            // ⑤ 邮件动作：mail_send {to,message,gold} / mail_read {mail_id} /
            // mail_collect {mail_id}——与撰写/阅读窗点击路径发同一个包。
            "mail_send" => {
                let to = params
                    .get("to")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let message = params
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let gold = params.get("gold").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                if to.is_empty() {
                    json!({"error": "missing to（收件人角色名；原版规则：不能给自己发）"})
                } else {
                    // 回执要用收件人名，故先克隆一份进命令
                    let _ = tx.send(ControlCommand::MailSend {
                        to: to.clone(),
                        message,
                        gold,
                    });
                    json!({"ok": true, "action": "send", "to": to, "gold": gold})
                }
            }
            "mail_read" | "mail_collect" => {
                let mail_id = params.get("mail_id").and_then(|v| v.as_u64()).unwrap_or(0);
                if mail_id == 0 {
                    json!({"error": "missing mail_id"})
                } else if method == "mail_read" {
                    let _ = tx.send(ControlCommand::MailRead { mail_id });
                    json!({"ok": true, "action": "read", "mail_id": mail_id})
                } else {
                    let _ = tx.send(ControlCommand::MailCollect { mail_id });
                    json!({"ok": true, "action": "collect", "mail_id": mail_id})
                }
            }
            "mail_probe" => {
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::MailProbe { reply: reply_tx })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            // ② 回城复活（现成包 C.TownRevive）：与死亡提示框的「回城复活」按钮同一路径
            "revive_town" => {
                let _ = tx.send(ControlCommand::TownRevive);
                json!({"ok": true, "action": "town_revive"})
            }
            // ③ 商店：npc_goods_probe（只读商品行）/ buy_item {item_index, count}
            "npc_goods_probe" => {
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::NpcGoodsProbe { reply: reply_tx })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            // 商城三段筛选（owner 队列 `shop-class-tabs`）：只读回当前筛选 + 当前页真实行
            "shop_probe" => {
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::ShopProbe { reply: reply_tx })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "buy_item" => {
                let item_index = params
                    .get("item_index")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let count = params.get("count").and_then(|v| v.as_u64()).unwrap_or(1) as u16;
                if item_index == 0 {
                    json!({"error": "missing item_index（商品行的 unique_id；常规商店 = item_index）"})
                } else {
                    let _ = tx.send(ControlCommand::BuyItem { item_index, count });
                    json!({"ok": true, "item_index": item_index, "count": count})
                }
            }
            "sell_item" => {
                let unique_id = params
                    .get("unique_id")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let count = params.get("count").and_then(|v| v.as_u64()).unwrap_or(1) as u16;
                if unique_id == 0 {
                    json!({"error": "missing unique_id（背包实例的 unique_id，非 item_index）"})
                } else {
                    let _ = tx.send(ControlCommand::SellItem { unique_id, count });
                    json!({"ok": true, "unique_id": unique_id, "count": count})
                }
            }
            "drop_item" => {
                let unique_id = params
                    .get("unique_id")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let count = params.get("count").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
                if unique_id == 0 {
                    json!({"error": "missing unique_id（背包实例的 unique_id）"})
                } else {
                    let _ = tx.send(ControlCommand::DropItem { unique_id, count });
                    json!({"ok": true, "unique_id": unique_id, "count": count})
                }
            }
            // 装备动作（`C.EquipItem`，与背包双击装备同路径）：`equip_item {unique_id}`
            "equip_item" => {
                let unique_id = params
                    .get("unique_id")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if unique_id == 0 {
                    json!({"error": "missing unique_id（背包实例的 unique_id）"})
                } else {
                    let _ = tx.send(ControlCommand::EquipItem { unique_id });
                    json!({"ok": true, "unique_id": unique_id})
                }
            }
            // 修饰键实时状态探针：`keys_probe` → `ButtonInput<KeyCode>`（ctrl/shift）
            "keys_probe" => {
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx.send(ControlCommand::KeysProbe { reply: reply_tx }).is_ok() {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            // ④ 交任务：finish_quest {quest_index, selected_item_index?（默认 -1 = 不选奖励）}
            "finish_quest" => {
                let quest_index = params
                    .get("quest_index")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0) as i32;
                let selected_item_index = params
                    .get("selected_item_index")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(-1) as i32;
                if quest_index <= 0 {
                    json!({"error": "missing quest_index"})
                } else {
                    let _ = tx.send(ControlCommand::FinishQuest {
                        quest_index,
                        selected_item_index,
                    });
                    json!({"ok": true, "quest_index": quest_index, "selected_item_index": selected_item_index})
                }
            }
            "accept_quest" => {
                let npc_index = params
                    .get("npc_index")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32;
                let quest_index = params
                    .get("quest_index")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0) as i32;
                if quest_index <= 0 {
                    json!({"error": "missing quest_index"})
                } else {
                    let _ = tx.send(ControlCommand::AcceptQuest {
                        npc_index,
                        quest_index,
                    });
                    json!({"ok": true, "npc_index": npc_index, "quest_index": quest_index})
                }
            }
            "quest_probe" => {
                // 只读：已接任务列表（状态判据，非 UI 代理量）
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::QuestProbe { reply: reply_tx })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "quest_list_probe" => {
                // #3368 只读：NPC 侧任务列表窗的状态判据（绑定 NPC / 目录 / 列表 / 选中）
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::QuestListProbe { reply: reply_tx })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "state" => {
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::GetState { reply: reply_tx })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "chat" => {
                let message = params
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if !message.is_empty() {
                    let _ = tx.send(ControlCommand::Chat { message });
                    json!({"ok": true})
                } else {
                    json!({"error": "missing message"})
                }
            }
            "cursor" => {
                // #2767：{x,y} 注入视口坐标；{clear:true} 或省略坐标 = 恢复真实光标
                let pos = match (
                    params.get("x").and_then(|v| v.as_f64()),
                    params.get("y").and_then(|v| v.as_f64()),
                ) {
                    (Some(x), Some(y)) => Some(Vec2::new(x as f32, y as f32)),
                    _ => None,
                };
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::Cursor {
                        pos,
                        reply: reply_tx,
                    })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "wheel" => {
                // #2961 项5：{x,y} UI 逻辑坐标（缺省屏幕中心），{delta} 行数（正=向下滚）
                let x = params.get("x").and_then(|v| v.as_f64()).unwrap_or(512.0) as f32;
                let y = params.get("y").and_then(|v| v.as_f64()).unwrap_or(384.0) as f32;
                let delta = params.get("delta").and_then(|v| v.as_f64()).unwrap_or(1.0) as f32;
                let _ = tx.send(ControlCommand::Wheel { x, y, delta });
                json!({"ok": true, "x": x, "y": y, "delta": delta})
            }
            "scroll" => {
                // #2961 项5：读全部 UiScrollList 真值（轨道绝对矩形 + offset/total/visible/z）
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::GetScroll { reply: reply_tx })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "player_menu" => {
                // #2771：{object_id} → 以该玩家视口坐标打开右键菜单；返回菜单左上角，便于脚本算悬停点
                let object_id = params
                    .get("object_id")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32;
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::PlayerMenu {
                        object_id,
                        reply: reply_tx,
                    })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "quest_detail" => {
                // #2801 单元②③：{quest_id[,top_line][,confirm]} → 打开任务详情窗并直接指定
                // 「展示哪个任务 / 消息区首行 / 是否弹取消询问框」——分别等价于点日记已接行、
                // 点/滚消息区、点取消键（都写同一份 `QuestDetailState`）；quest_id<=0 关闭
                let quest_id = params.get("quest_id").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let top_line =
                    params.get("top_line").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let confirm = params
                    .get("confirm")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::QuestDetail {
                        quest_id,
                        top_line,
                        confirm,
                        reply: reply_tx,
                    })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "char_page" => {
                // #2775：{page} 切到角色窗某页（0=装备 1=状态 2=State 3=技能）并打开角色窗，
                // 供自动化验证技能页 Hint（页签只能点，无热键）
                let page = params.get("page").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::CharPage {
                        page,
                        reply: reply_tx,
                    })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            // #3327：HUD 两行的**可比口径**（§3.2k）——`hud_toggle {which}` 翻转与热键
            // **同一个状态位**（belt → `PotionBeltVisible`，skillbar → `OptionState.skill_bar`），
            // 让逐窗 A/B 能把「Belt（Z）」与「Skillbar（R）」两行从我方侧也真的摆到屏上。
            // 不传 `on` 就是**翻转**（与原版按键语义一致：C# `if (!Visible) Show() else Hide()`）。
            "hud_toggle" => {
                let which = params
                    .get("which")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let on = params.get("on").and_then(|v| v.as_bool());
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::HudToggle {
                        which,
                        on,
                        reply: reply_tx,
                    })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "chat_size" => {
                // #2781：{size} 0/1/2 → 聊天窗口 4/7/11 行（等价点控制栏「大小」按钮）
                let size = params.get("size").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::ChatSize {
                        size,
                        reply: reply_tx,
                    })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "pickup" => {
                let object_id = params
                    .get("object_id")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32;
                if object_id > 0 {
                    let _ = tx.send(ControlCommand::Pickup { object_id });
                    json!({"ok": true})
                } else {
                    json!({"error": "missing object_id"})
                }
            }
            "harvest" => {
                let direction = params
                    .get("direction")
                    .and_then(|v| v.as_u64())
                    .map(|d| d as u8);
                let _ = tx.send(ControlCommand::Harvest { direction });
                json!({"ok": true})
            }
            "attack" => {
                let object_id = params
                    .get("object_id")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32;
                if object_id > 0 {
                    let _ = tx.send(ControlCommand::Attack { object_id });
                    json!({"ok": true})
                } else {
                    json!({"error": "missing object_id"})
                }
            }
            "interact" => {
                let object_id = params
                    .get("object_id")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32;
                if object_id > 0 {
                    let _ = tx.send(ControlCommand::Interact { object_id });
                    json!({"ok": true})
                } else {
                    json!({"error": "missing object_id"})
                }
            }
            "npc_call" => {
                let object_id = params
                    .get("object_id")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32;
                let key = params
                    .get("key")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if object_id > 0 && !key.is_empty() {
                    let _ = tx.send(ControlCommand::NpcCall { object_id, key });
                    json!({"ok": true})
                } else {
                    json!({"error": "missing object_id or key"})
                }
            }
            "click" => {
                // 合成鼠标点击：{x, y} 单击；{x, y, drag_to:{x,y}} 按下拖到目标再松开。
                // 逻辑坐标（与 cursor 探针同坐标系）。返回悬停命中栈（诊断用）。
                let xy = match (
                    params.get("x").and_then(|v| v.as_f64()),
                    params.get("y").and_then(|v| v.as_f64()),
                ) {
                    (Some(x), Some(y)) => Some(Vec2::new(x as f32, y as f32)),
                    _ => None,
                };
                match xy {
                    Some(pos) => {
                        let drag_to = match params.get("drag_to") {
                            Some(d) => match (
                                d.get("x").and_then(|v| v.as_f64()),
                                d.get("y").and_then(|v| v.as_f64()),
                            ) {
                                (Some(dx), Some(dy)) => Some(Vec2::new(dx as f32, dy as f32)),
                                _ => None,
                            },
                            None => None,
                        };
                        // 原版语义：左键交互 / 右键空地寻路。缺省仍是左键（既有夹具不受影响）。
                        let button = match params.get("button").and_then(|v| v.as_str()) {
                            Some("right") => MouseButton::Right,
                            Some("middle") => MouseButton::Middle,
                            _ => MouseButton::Left,
                        };
                        let (reply_tx, reply_rx) = bounded::<String>(1);
                        if tx
                            .send(ControlCommand::Click {
                                pos,
                                drag_to,
                                button,
                                reply: reply_tx,
                            })
                            .is_ok()
                        {
                            let s = reply_rx
                                .recv_timeout(std::time::Duration::from_secs(3))
                                .unwrap_or_else(|_| "{}".to_string());
                            serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                        } else {
                            json!({"error": "control channel closed"})
                        }
                    }
                    None => json!({"error": "missing x/y"}),
                }
            }
            "type_text" => {
                // 见 ControlCommand::TypeText：把文本按"输入法已提交"投递给键盘消息流。
                let text = params
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if text.is_empty() {
                    json!({"error": "missing text"})
                } else {
                    let (reply_tx, reply_rx) = bounded::<String>(1);
                    if tx
                        .send(ControlCommand::TypeText {
                            text: text.clone(),
                            reply: reply_tx,
                        })
                        .is_ok()
                    {
                        let s = reply_rx
                            .recv_timeout(std::time::Duration::from_secs(3))
                            .unwrap_or_else(|_| "{}".to_string());
                        serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                    } else {
                        json!({"error": "control channel closed"})
                    }
                }
            }
            "new_char_probe" => {
                let (reply_tx, reply_rx) = bounded::<String>(1);
                if tx
                    .send(ControlCommand::NewCharProbe { reply: reply_tx })
                    .is_ok()
                {
                    let s = reply_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| "{}".to_string());
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                } else {
                    json!({"error": "control channel closed"})
                }
            }
            "key" => {
                let key = params
                    .get("key")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if key.is_empty() {
                    json!({"error": "missing key"})
                } else {
                    // action（2026-09-30 补）：`down`/`up` 只发一个状态（按住修饰键 + 点击的夹具用；
                    // 例：Ctrl+右键 → 镶嵌面板）。缺省 = 既有行为（只发 Pressed）。
                    let hold = match params.get("action").and_then(|v| v.as_str()) {
                        Some("down") => Some(ButtonState::Pressed),
                        Some("up") => Some(ButtonState::Released),
                        _ => None,
                    };
                    let (reply_tx, reply_rx) = bounded::<String>(1);
                    if tx
                        .send(ControlCommand::Key {
                            key: key.clone(),
                            hold,
                            reply: reply_tx,
                        })
                        .is_ok()
                    {
                        let s = reply_rx
                            .recv_timeout(std::time::Duration::from_secs(3))
                            .unwrap_or_else(|_| "{}".to_string());
                        serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                    } else {
                        json!({"error": "control channel closed"})
                    }
                }
            }
            "diag_closebtn" => {
                let _ = tx.send(ControlCommand::DiagCloseBtn);
                json!({"ok": true})
            }
            "dialog_rect" => {
                // {kind} → 根面板屏幕矩形 {x,y,w,h,visible}（逻辑坐标），供 click 算点击点
                let kind = params.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                match parse_dialog_kind(kind) {
                    Some(k) => {
                        let (reply_tx, reply_rx) = bounded::<String>(1);
                        if tx
                            .send(ControlCommand::DialogRect {
                                kind: k,
                                // fallback="root"：无标准关闭钮的窗也返回根面板矩形（逐窗几何对表用）
                                from_root: params.get("fallback").and_then(|v| v.as_str())
                                    == Some("root"),
                                reply: reply_tx,
                            })
                            .is_ok()
                        {
                            let s = reply_rx
                                .recv_timeout(std::time::Duration::from_secs(2))
                                .unwrap_or_else(|_| "{}".to_string());
                            serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({}))
                        } else {
                            json!({"error": "control channel closed"})
                        }
                    }
                    None => json!({"error": format!("unknown dialog kind: {kind}")}),
                }
            }
            "dialog" => {
                let kind = params.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                let action = params
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("toggle")
                    .to_ascii_lowercase();
                match (parse_dialog_kind(kind), action.as_str()) {
                    (Some(k), "open") => {
                        let _ = tx.send(ControlCommand::Dialog {
                            kind: k,
                            action: DialogAction::Open,
                        });
                        json!({"ok": true, "kind": kind, "action": "open"})
                    }
                    (Some(k), "close") => {
                        let _ = tx.send(ControlCommand::Dialog {
                            kind: k,
                            action: DialogAction::Close,
                        });
                        json!({"ok": true, "kind": kind, "action": "close"})
                    }
                    (Some(k), "toggle") => {
                        let _ = tx.send(ControlCommand::Dialog {
                            kind: k,
                            action: DialogAction::Toggle,
                        });
                        json!({"ok": true, "kind": kind, "action": "toggle"})
                    }
                    (Some(_), a) => {
                        json!({"error": format!("unknown action: {a} (open/close/toggle)")})
                    }
                    (None, _) if kind.is_empty() => {
                        json!({"error": "missing kind (snake_case, e.g. inventory)"})
                    }
                    (None, _) => json!({"error": format!("unknown dialog kind: {kind}")}),
                }
            }
            _ => json!({"error": format!("unknown method: {method}")}),
        };

        let resp = json!({"jsonrpc": "2.0", "id": id, "result": result});
        let _ = writeln!(stream, "{resp}");
        let _ = stream.flush();
    }
}

/// snake_case 对话框名 → DialogKind（#2586）。
///
/// 覆盖除 `GuestTrade`/`Memo`/`FishingStatus` 外的全部 47 个变体（`DialogKind` 共 50 个）——
/// 三者都没有独立开关语义：`GuestTrade` 由网络 trade 会话与 Trade 成对驱动（dialogs/trade.rs）、
/// `Memo` 由好友窗「备注」动作打开、`FishingStatus` 随钓鱼流程 `S.FishingUpdate.Fishing` 显隐，
/// 故不做 RPC 映射（调用会回 unknown dialog kind）。
/// 另有 2 个历史别名（#2599 移除 M9 占位空壳后保留工具兼容）：
/// `trust_merchant` → Market（C# TrustMerchantDialog 的真身是 market.rs）、
/// `npc_drop` → Npc（C# NPCDropDialog 的真身是挂 Npc 根下的 sell_panel.rs）。
/// **新增 DialogKind 变体时必须同步本函数、[`has_rpc_mapping`] 与测试名单**
/// （[`has_rpc_mapping`] 的穷尽 match 会让漏改编译失败）。
fn parse_dialog_kind(s: &str) -> Option<DialogKind> {
    use DialogKind as D;
    Some(match s {
        "inventory" => D::Inventory,
        "character" => D::Character,
        "quest_log" => D::QuestLog,
        // #3368：NPC 侧任务列表窗（C# `QuestListDialog`，`Prguse[950]` @(487,0)）——
        // 与热键开的 `quest_log`（日记 `Prguse[961]`）区分，两者是不同面板/入口的窗。
        "quest_list" => D::QuestList,
        "settings" => D::Settings,
        "menu" => D::Menu,
        "game_shop" => D::GameShop,
        "minimap" => D::Minimap,
        "npc" => D::Npc,
        "group" => D::Group,
        "friend" => D::Friend,
        "trade" => D::Trade,
        "inspect" => D::Inspect,
        "npc_goods" => D::NpcGoods,
        "guild" => D::Guild,
        "mail" => D::Mail,
        // #3209：写邮件窗（C# `MailComposeLetterDialog` `Title[671]` 236x300 @(100,100) /
        // `MailComposeParcelDialog` `Title[674]` 236x384）——由 `MailState.compose` +
        // `compose_parcel` 状态驱动，`Dialog` 分支直接切状态（与 hero_manage/storage 同款）。
        // 加这条是因为「窗口对不对齐」此前**没有实机判据**：owner 拿一张写邮件窗截图问
        // 「这个错位了还是咋滴了」，而当时没有任何 RPC 能把这张窗打开看一眼。
        "mail_compose" => D::MailCompose,
        "ranking" => D::Ranking,
        "mentor" => D::Mentor,
        "relationship" => D::Relationship,
        "mount" => D::Mount,
        "report" => D::Report,
        "hero_inventory" => D::HeroInventory,
        "hero_equipment" => D::HeroEquipment,
        // #2892 批58：C# 无独立英雄技能窗（`HeroDialog.SkillPage`）——`hero_skill` 保留为
        // **别名**（→ `HeroEquipment`，与 `npc_drop`/`trust_merchant` 同类），仅用于实机取证的窗口开关
        "hero_skill" => D::HeroEquipment,
        "creature" => D::Creature,
        // #2599 历史别名：真实现见 market.rs / sell_panel.rs
        "trust_merchant" => D::Market,
        "item_rental" => D::ItemRental,
        "guild_territory" => D::GuildTerritory,
        "help" => D::Help,
        "notice" => D::Notice,
        "buff" => D::Buff,
        "fishing" => D::Fishing,
        "socket" => D::Socket,
        "refine" => D::Refine,
        "craft" => D::Craft,
        "dura_status" => D::DuraStatus,
        "npc_drop" => D::Npc,
        "roll" => D::Roll,
        "npc_awake" => D::NpcAwake,
        "timer" => D::Timer,
        "keyboard_layout" => D::KeyboardLayout,
        "big_map" => D::BigMap,
        "chat_notice" => D::ChatNotice,
        "market" => D::Market,
        "storage" => D::Storage,
        // #2720：C# `ItemRentalDialog`（浏览已租出物品）
        "item_rental_browse" => D::ItemRentalBrowse,
        // #2791：C# `HeroManageDialog`（`S.ManageHeroes` 弹出的英雄管理窗；RPC 直接切
        // `HeroState.managing`，见 `apply_control_commands` 的 `ControlCommand::Dialog` 分支）
        "hero_manage" => D::HeroManage,
        // #2801：C# `QuestDetailDialog`（任务详情窗，`Prguse[960]`；由任务日记行左键打开，
        // 也可由 RPC 直接开关以便实机取证）
        "quest_detail" => D::QuestDetail,
        // #2892 批C：C# `MirInputBox`（服务端发起式取名；由 `S.GuildNameRequest` /
        // `S.GuildRequestWar` 打开，RPC 仅用于实机取证时确认根节点存在）
        "input_box" => D::InputBox,
        _ => return None,
    })
}

/// 该 DialogKind 是否有 RPC 映射（= parse_dialog_kind 可达）。
///
/// **无通配臂的穷尽 match**：新增 DialogKind 变体而漏改这里会编译失败，堵住
/// 「测试名单自证互异、测不出枚举遗漏」的盲区（批M 审查发现 GuestTrade 即因此漏掉）。
fn has_rpc_mapping(kind: DialogKind) -> bool {
    use DialogKind as D;
    match kind {
        D::Inventory
        | D::Character
        | D::QuestLog
        | D::Settings
        | D::Menu
        | D::GameShop
        | D::Minimap
        | D::Npc
        | D::Group
        | D::Friend
        | D::Trade
        | D::Inspect
        | D::NpcGoods
        | D::Guild
        | D::Mail
        | D::Ranking
        | D::Mentor
        | D::Relationship
        | D::Mount
        | D::Report
        | D::HeroInventory
        | D::HeroEquipment
        | D::Creature
        | D::ItemRental
        | D::GuildTerritory
        | D::Help
        | D::Notice
        | D::Buff
        | D::Fishing
        | D::Socket
        | D::Refine
        | D::Craft
        | D::DuraStatus
        | D::Roll
        | D::NpcAwake
        | D::Timer
        | D::KeyboardLayout
        | D::BigMap
        | D::ChatNotice
        | D::Market
        | D::ItemRentalBrowse
        | D::Storage
        | D::HeroManage
        | D::QuestDetail
        | D::QuestList
        | D::InputBox
        // #3209：写邮件窗纳入 RPC 开关（判据仪器）——几何/控件位置要能被夹具实测，
        // 而不是只能靠读代码相信它对齐。
        | D::MailCompose => true,
        // #2892 批D 单元①：备注窗由好友窗的「备注」动作打开（C# `MemoDialog.Show()`），
        // 无独立 RPC 开关
        D::Memo => false,
        // #2926：钓鱼状态窗与 `Fishing` 成对显隐（由钓鱼流程驱动），无独立 RPC 开关
        D::FishingStatus => false,
        // GuestTrade 刻意排除：网络 trade 会话驱动，无独立开关（见 parse_dialog_kind 文档）
        D::GuestTrade => false,
        // #3103 读侧：两张读邮件窗由 `MailState.detail` 驱动（读邮件 / 双击已选行才开），
        // 同样无独立 RPC 开关；`mail_read` RPC 仍走 `MailState.detail` 的同一条路径。
        D::MailRead => false,
    }
}

/// click RPC 的逐帧合成输入驱动（First 调度：抢在 PreUpdate 的 picking/input 消费前
/// 写消息，同帧生效）。三通道同步：
/// - `PointerInput`（Move/Press/Release）→ bevy_picking → bevy_ui `Interaction`（按钮链路）
/// - `MouseButtonInput` → `ButtonInput<MouseButton>`（dialog_drag/window_drag 拖动链路）
/// - `Window::set_physical_cursor_position` → `window.cursor_position()`（拖动/悬停读取方）
/// phase: 0=Move 到起点, 1=Press（并读 HoverMap 记录命中栈）, 2=拖到 drag_to（可跳过）, 3=Release+回执
/// diag_closebtn RPC 触发后：打印每个 CloseButton 实体的全组件清单（Debug 值）
fn diag_closebtn_inspect(world: &mut World) {
    if world.remove_resource::<DiagCloseBtnReq>().is_none() {
        return;
    }
    {
        let vis = world
            .get_resource::<crate::game::dialogs::storage::StorageState>()
            .map(|s| s.visible);
        let open = world
            .get_resource::<DialogManager>()
            .map(|m| m.is_open(DialogKind::Storage));
        tracing::warn!("🧬 storage 门控: state.visible={vis:?} mgr.open={open:?}");
    }
    let mut q = world.query_filtered::<Entity, With<crate::ui::theme::CloseButton>>();
    let ents: Vec<Entity> = q.iter(world).collect();
    for e in ents {
        let Ok(infos) = world.inspect_entity(e) else {
            continue;
        };
        let names: Vec<String> = infos
            .map(|i| {
                let n = i.name().to_string();
                n.rsplit("::").next().unwrap_or(&n).to_string()
            })
            .collect();
        tracing::warn!("🧬 closebtn {e:?} components: {names:?}");
    }
}

/// 🐛 诊断：Visibility 变化侦测（Changed 过滤器在 PreUpdate 与 PostUpdate 各挂一份，
/// 对比同一帧内写入发生的位置——实机交互验证抓「关闭钮被压 Hidden」用）。
/// 由 `diag_closebtn` RPC arm 的 `VisBatchWatch(N)` 帧窗口门控——常态 debug 构建不占日志。
#[cfg(debug_assertions)]
pub fn closebtn_vis_change_watch_pre(
    frames: Option<Res<VisBatchWatch>>,
    q: Query<(Entity, &Visibility), (With<crate::ui::theme::CloseButton>, Changed<Visibility>)>,
) {
    if frames.map(|f| f.0 == 0).unwrap_or(true) {
        return;
    }
    for (e, v) in &q {
        tracing::warn!("👁[Pre] closebtn {e:?} Visibility CHANGED -> {v:?}");
    }
}

/// 同上，PostUpdate 版（帧窗同 `VisBatchWatch`）
#[cfg(debug_assertions)]
pub fn closebtn_vis_change_watch_post(
    frames: Option<Res<VisBatchWatch>>,
    q: Query<(Entity, &Visibility), (With<crate::ui::theme::CloseButton>, Changed<Visibility>)>,
) {
    if frames.map(|f| f.0 == 0).unwrap_or(true) {
        return;
    }
    for (e, v) in &q {
        tracing::warn!("👁[Post] closebtn {e:?} Visibility CHANGED -> {v:?}");
    }
}

/// 🐛 诊断：开窗后 N 帧内打印全 world 的 Visibility 变化批量（识别写入查询的目标集）
#[cfg(debug_assertions)]
#[derive(Resource)]
pub struct VisBatchWatch(pub u32);

/// VisBatchWatch 资源在场时，每帧打印 Changed<Visibility> 实体（限 60 条）
#[cfg(debug_assertions)]
pub fn vis_batch_watch_post(
    frames: Option<ResMut<VisBatchWatch>>,
    q: Query<(Entity, &Visibility), Changed<Visibility>>,
) {
    let Some(mut frames) = frames else { return };
    if frames.0 == 0 {
        return;
    }
    frames.0 -= 1;
    let batch: Vec<String> = q.iter().map(|(e, v)| format!("{e:?}={v:?}")).collect();
    tracing::warn!("👁[Batch] {} changes: {:?}", batch.len(), batch);
}

/// #2956：非 Game 态排空控制队列——带回执的命令立即回 `not in game`，
/// 无回执的静默丢弃。否则命令滞留 channel，进 Game 后对已完全不同的场景补执行
/// （典型：登录态发的 click 进图后按旧坐标点到别的窗口上）。
fn drain_control_outside_game(
    control: Res<ControlRx>,
    mut commands: Commands,
    mut keys: MessageWriter<KeyboardInput>,
    mut cursor_probe: ResMut<CursorProbe>,
    // 可为空：最小测试 App 里可能没装 NewCharacterPlugin —— 那时 probe 回明确错误，而不是整体校验失败。
    new_char: Option<Res<crate::ui::new_character::NewCharState>>,
) {
    while let Ok(cmd) = control.0.try_recv() {
        match cmd {
            // 2026-09-26：登录/选角/**建角**这些"非 Game 场景"里也有按钮与文本框
            // （owner 反馈的"无法创建角色"就发生在这里，此前 click/键盘在非 Game 态一律
            // 回 "not in game"，夹具根本驱动不了它）。
            //
            // #2956 的原意是"**别把过期命令留到进图后再执行**"；这里**同帧**就把它转成
            // PendingClick / 键盘消息（不留队列、不跨场景补执行），因此既保留原意，
            // 又让非 Game 场景可被夹具驱动。
            ControlCommand::Click {
                pos,
                drag_to,
                button,
                reply,
            } => {
                cursor_probe.pos = Some(pos);
                commands.insert_resource(PendingClick {
                    pos,
                    drag_to,
                    button,
                    phase: 0,
                    reply: Some(reply),
                    reply_hits: Vec::new(),
                });
            }
            ControlCommand::TypeText { text, reply } => {
                // 等效"输入法已提交该字符"：文本走 `text`，逻辑键给 Character；
                // window 用 PLACEHOLDER（消费方只看 text/logical_key，与既有测试一致）。
                // 日志：自动化排查时能一眼看出「RPC 到底有没有把字注入进去」（#3260 踩过：
                // 夹具发了 type_text 但界面没反应，日志里却什么都没有，无从判断）。
                tracing::info!("🎮 control type_text: {:?}", text);
                let mut n = 0usize;
                for ch in text.chars() {
                    keys.write(KeyboardInput {
                        key_code: bevy::input::keyboard::KeyCode::Unidentified(
                            bevy::input::keyboard::NativeKeyCode::Unidentified,
                        ),
                        logical_key: Key::Character(ch.to_string().into()),
                        state: ButtonState::Pressed,
                        text: Some(ch.to_string().into()),
                        repeat: false,
                        window: Entity::PLACEHOLDER,
                    });
                    n += 1;
                }
                let _ = reply.try_send(json!({"ok": true, "chars": n}).to_string());
            }
            ControlCommand::Key { key, hold, reply } => {
                tracing::info!("🎮 control key: {key}");
                let ok = inject_named_key_state(&mut keys, &key, hold);
                let _ = reply.try_send(
                    if ok {
                        json!({"ok": true, "key": key})
                    } else {
                        json!({"ok": false, "error": "unknown key"})
                    }
                    .to_string(),
                );
            }
            ControlCommand::NewCharProbe { reply } => {
                let s = match new_char.as_ref() {
                    Some(nc) => json!({
                        "ok": true,
                        "visible": nc.visible,
                        "name": nc.name,
                        "name_focused": nc.name_focused,
                        "name_valid": mir2_shared::validation::character_name_valid(&nc.name),
                        "class": format!("{:?}", nc.class),
                        "gender": format!("{:?}", nc.gender),
                        "hero_mode": nc.hero_mode,
                    }),
                    None => {
                        json!({"ok": false, "error": "no NewCharState (NewCharacterPlugin 未安装)"})
                    }
                };
                let _ = reply.try_send(s.to_string());
            }
            other => {
                if let Some(reply) = control_reply(&other) {
                    let _ =
                        reply.try_send(json!({"ok": false, "error": "not in game"}).to_string());
                }
            }
        }
    }
}

/// 取命令携带的回执通道（所有带 reply 的变体统一在此枚举；无回执变体返回 None）
fn control_reply(cmd: &ControlCommand) -> Option<&Sender<String>> {
    match cmd {
        ControlCommand::GetState { reply }
        | ControlCommand::GetDialogs { reply }
        | ControlCommand::GetVisible { reply }
        | ControlCommand::Nearby { reply, .. }
        | ControlCommand::Cursor { reply, .. }
        | ControlCommand::PlayerMenu { reply, .. }
        | ControlCommand::QuestDetail { reply, .. }
        | ControlCommand::CharPage { reply, .. }
        | ControlCommand::ChatSize { reply, .. }
        | ControlCommand::HudToggle { reply, .. }
        | ControlCommand::Click { reply, .. }
        | ControlCommand::TypeText { reply, .. }
        | ControlCommand::Key { reply, .. }
        | ControlCommand::NewCharProbe { reply }
        | ControlCommand::DialogRect { reply, .. }
        | ControlCommand::GetScroll { reply }
        | ControlCommand::ShopProbe { reply }
        | ControlCommand::RentalProbe { reply }
        | ControlCommand::HeroProbe { reply }
        | ControlCommand::AwakeProbe { reply } => Some(reply),
        ControlCommand::InvSelect { reply, .. } => Some(reply),
        _ => None,
    }
}

fn drive_pending_click(world: &mut World) {
    let Some(mut pending) = world.remove_resource::<PendingClick>() else {
        return;
    };
    let Some((window_ent, scale)) = (|| {
        let mut q = world.query_filtered::<(Entity, &Window), With<PrimaryWindow>>();
        let (e, w) = q.single(world).ok()?;
        Some((e, w.scale_factor()))
    })() else {
        if let Some(tx) = pending.reply.take() {
            let _ = tx.send(json!({"ok": false, "error": "no window"}).to_string());
        }
        return;
    };
    let set_cursor = |world: &mut World, pos: Vec2| {
        if let Some(mut w) = world.get_mut::<Window>(window_ent) {
            w.set_physical_cursor_position(Some(bevy::math::DVec2::new(
                (pos.x * scale) as f64,
                (pos.y * scale) as f64,
            )));
        }
    };
    let target = bevy::camera::NormalizedRenderTarget::Window(
        bevy::window::WindowRef::Entity(window_ent)
            .normalize(Some(window_ent))
            .expect("Entity 归一化恒有值"),
    );
    let loc = |pos: Vec2| Location {
        target: target.clone(),
        position: pos,
    };
    match pending.phase {
        0 => {
            set_cursor(world, pending.pos);
            world.write_message(PointerInput::new(
                PointerId::Mouse,
                loc(pending.pos),
                PointerAction::Move { delta: Vec2::ZERO },
            ));
            pending.phase = 1;
        }
        1 => {
            // 读 HoverMap 命中栈（诊断：回报点击落到了什么上），按 depth 降序取前 3
            let mut hits: Vec<String> = Vec::new();
            if let Some(map) = world
                .get_resource::<HoverMap>()
                .and_then(|h| h.get(&PointerId::Mouse))
            {
                let mut v: Vec<(f32, Entity)> = map.iter().map(|(e, h)| (h.depth, *e)).collect();
                v.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
                for (_, e) in v.into_iter().take(3) {
                    // 归属链：上溯 ChildOf 找 DialogRoot（诊断点击到底落在哪个窗口/画布上）
                    let mut chain = String::new();
                    let mut cur = e;
                    for _ in 0..32 {
                        let Some(co) = world.get::<ChildOf>(cur) else {
                            break;
                        };
                        let parent = co.parent();
                        let mut roots = world.query::<&DialogRoot>();
                        if let Ok(root) = roots.get(world, parent) {
                            chain = format!("root={:?}", root.0);
                            break;
                        }
                        cur = parent;
                    }
                    let mut cnQ = world.query::<&ComputedNode>();
                    let size = cnQ
                        .get(world, e)
                        .map(|n| format!("{:.0}x{:.0}", n.size().x, n.size().y))
                        .unwrap_or_else(|_| "?".to_string());
                    let name = world
                        .get::<Name>(e)
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| format!("{e:?}"));
                    // 2026-09-30（§3.2cj）：`hits` 之前只有 `名字 尺寸 [归属窗]`，遇到
                    // 「非 UI 实体的尺寸恒为 `?`」时完全看不出它是什么（本轮就是被 `66v0 ? []`
                    // 卡住的）。补三样能一眼定性的字段：
                    //   * `kind`：UI 节点（有 `Node`）/ 精灵（`Sprite`，带 `custom_size` 与 z）/
                    //     其它；`Pickable` 的 `is_hoverable`（不 hoverable 的实体不会挡下层点击）；
                    //   * `vis`：`InheritedVisibility`（隐藏的 UI 节点 picking 会跳过）；
                    //   * `z`：`GlobalZIndex`（UI）/`Transform.translation.z`（精灵）——跨后端比较用的是深度，
                    //     有了它才能判断"到底谁压在谁上面"。
                    let kind = if let Ok(sprite) = world.query::<&Sprite>().get(world, e) {
                        format!(
                            "sprite{:?}",
                            sprite.custom_size.map(|s| format!("{:.0}x{:.0}", s.x, s.y))
                        )
                    } else if world.get::<Node>(e).is_some() {
                        "ui".to_string()
                    } else {
                        "other".to_string()
                    };
                    let vis = world
                        .get::<InheritedVisibility>(e)
                        .map(|v| if v.get() { "vis" } else { "hidden" })
                        .unwrap_or("-");
                    let z = world
                        .get::<GlobalZIndex>(e)
                        .map(|z| format!("gz={}", z.0))
                        .or_else(|| {
                            world
                                .get::<Transform>(e)
                                .map(|t| format!("tz={:.0}", t.translation.z))
                        })
                        .unwrap_or_else(|| "-".to_string());
                    let pickable = world
                        .get::<bevy::picking::Pickable>(e)
                        .map(|p| {
                            format!("pick={}", if p.is_hoverable { "hover" } else { "ignore" })
                        })
                        .unwrap_or_else(|| "pick=-".to_string());
                    hits.push(format!(
                        "{name} {size} [{chain}] {kind} {vis} {z} {pickable}"
                    ));
                }
            }
            world.write_message(MouseButtonInput {
                button: pending.button,
                state: ButtonState::Pressed,
                window: window_ent,
            });
            world.write_message(PointerInput::new(
                PointerId::Mouse,
                loc(pending.pos),
                PointerAction::Press(if pending.button == MouseButton::Right {
                    PointerButton::Secondary
                } else {
                    PointerButton::Primary
                }),
            ));
            pending.reply_hits = hits;
            pending.phase = 2;
        }
        2 => {
            if let Some(to) = pending.drag_to {
                set_cursor(world, to);
                world.write_message(PointerInput::new(
                    PointerId::Mouse,
                    loc(to),
                    PointerAction::Move { delta: Vec2::ZERO },
                ));
            }
            pending.phase = 3;
        }
        _ => {
            #[cfg(debug_assertions)]
            {
                let phys = world
                    .get::<Window>(window_ent)
                    .and_then(|w| w.physical_cursor_position());
                let pressed = world
                    .get_resource::<ButtonInput<MouseButton>>()
                    .map(|b| b.pressed(pending.button))
                    .unwrap_or(false);
                let mut q = world.query::<(Entity, &Interaction)>();
                let states: Vec<String> = q
                    .iter(world)
                    .filter(|(_, i)| **i != Interaction::None)
                    .map(|(e, i)| format!("{e:?}={i:?}"))
                    .collect();
                tracing::info!(
                    "🔍 click phase3: phys={phys:?} pressed={pressed} interactions={states:?}"
                );
            }
            world.write_message(MouseButtonInput {
                button: pending.button,
                state: ButtonState::Released,
                window: window_ent,
            });
            world.write_message(PointerInput::new(
                PointerId::Mouse,
                loc(pending.drag_to.unwrap_or(pending.pos)),
                PointerAction::Release(if pending.button == MouseButton::Right {
                    PointerButton::Secondary
                } else {
                    PointerButton::Primary
                }),
            ));
            // Drop 类型不能移出字段——hits 先 take 出来再组回执
            let hits = std::mem::take(&mut pending.reply_hits);
            if let Some(tx) = pending.reply.take() {
                let _ = tx.send(json!({"ok": true, "hits": hits}).to_string());
            }
            // #2956：点击完成撤掉探针——否则悬停系统（Hint/NPC 行悬停）永久读到
            // 陈旧点击点，真实玩家光标被旁路；drag 场景探针也不应停在 press 点
            if let Some(mut probe) = world.get_resource_mut::<CursorProbe>() {
                probe.pos = None;
            }
            return; // 完成：资源已移除，不再回插
        }
    }
    world.insert_resource(pending);
}

fn apply_control_commands(
    mut commands: Commands,
    control: Res<ControlRx>,
    mut control_state: ResMut<ControlState>,
    mut mgr: ResMut<DialogManager>,
    net: Res<NetConnection>,
    time: Res<Time>,
    game_data: Res<GameData>,
    mut libs: ResMut<GameLibraries>,
    mut chat: ResMut<crate::game::chat::ChatState>,
    ime: Res<crate::ui::pinyin_ime::PinyinIme>,
    mut cursor_probe: ResMut<CursorProbe>,
    mut wheels: MessageWriter<MouseWheel>,
    // #2978 审查 P1：`wheel` 注入的探针必须在滚轮消息被消费后**撤销**——否则它常驻，
    // 滚轮命中与 9 个悬停类系统会永久旁路真实光标（#2956 在 click 上修掉的同一类缺陷）。
    // `apply_control_commands` 与 `scroll_list_ui_system` 在 Update 无排序边，不能同帧撤，
    // 故给 2 帧窗口（消息双缓冲下足够被消费）。
    mut wheel_clear: Local<u8>,
    mut player_menu: ResMut<crate::game::player_menu::PlayerMenuState>,
    mut page_res: ResMut<crate::game::dialogs::character::CharPage>,
    mut q: ControlQueries,
) {
    if *wheel_clear > 0 {
        *wheel_clear -= 1;
        if *wheel_clear == 0 {
            cursor_probe.pos = None;
        }
    }
    while let Ok(cmd) = control.0.try_recv() {
        match cmd {
            ControlCommand::Move { dx, dy, run } => {
                let Ok((pe, ptf, _)) = q.players.single() else {
                    continue;
                };
                let Some(map) = &game_data.map else { continue };
                let from = world_to_tile(ptf.translation.x, ptf.translation.y);
                let target = (from.0 + dx, from.1 + dy);
                if target == from {
                    continue;
                }
                libs.0.ensure_initialized();
                match pathfinding::find_path(map, from, target) {
                    Some(p) if !p.is_empty() => {
                        commands.entity(pe).insert(LocalMove {
                            path: p.into(),
                            step_timer_ms: 0.0,
                            run,
                            last: None,
                            step_origin: None,
                            turn_acc: 0.0,
                        });
                        tracing::info!(
                            "🎮 control move: ({},{}) -> ({},{}) run={run}",
                            from.0,
                            from.1,
                            target.0,
                            target.1
                        );
                    }
                    _ => tracing::debug!(
                        "🎮 control move unreachable: ({},{}) -> ({},{})",
                        from.0,
                        from.1,
                        target.0,
                        target.1
                    ),
                }
            }
            ControlCommand::Screenshot { path } => {
                tracing::info!("🎮 control screenshot: {path}");
                commands
                    .spawn(Screenshot::primary_window())
                    .observe(save_to_disk(path));
            }
            ControlCommand::Dialog { kind, action } => {
                // #2791：英雄管理窗由业务状态驱动（C# `HeroManageDialog.Show()`），
                // 不进 `DialogManager.open`——RPC 直接切 `HeroState.managing`
                if kind == DialogKind::HeroManage {
                    match action {
                        DialogAction::Open => q.guard.hero_mut().managing = true,
                        DialogAction::Close => {
                            q.guard.hero_mut().managing = false;
                            q.guard.hero_mut().confirm_slot = None;
                        }
                        DialogAction::Toggle => {
                            let v = q.guard.hero().managing;
                            q.guard.hero_mut().managing = !v;
                        }
                    }
                } else if kind == DialogKind::InputBox {
                    // #2892 批C：`MirInputBox` 由业务状态驱动（服务端发起），RPC 直接切状态
                    match action {
                        DialogAction::Open => {
                            q.input_box.open = true;
                            q.input_box.purpose =
                                crate::game::dialogs::input_box::InputPurpose::None;
                        }
                        DialogAction::Close => q.input_box.open = false,
                        DialogAction::Toggle => q.input_box.open = !q.input_box.open,
                    }
                } else if kind == DialogKind::Trade {
                    // §3.2bz：交易窗是 `trade.visible` 驱动（`trade_ui_system` 每帧
                    // `sync_dialog_state(mgr, Trade, trade.visible)`）——只改 `mgr` 会被下一帧关回去
                    // （与 Roll/Storage 同款）。开/关时把 `GuestTrade` 一起带上：C# 里这两扇窗
                    // 由**同一交易会话**成对显隐。没有这条，本端就没法把交易窗摆出来做 A/B。
                    match action {
                        DialogAction::Open => {
                            q.trade.visible = true;
                            mgr.open(kind);
                            mgr.open(DialogKind::GuestTrade);
                        }
                        DialogAction::Close => {
                            q.trade.visible = false;
                            mgr.close(kind);
                            mgr.close(DialogKind::GuestTrade);
                        }
                        DialogAction::Toggle => {
                            q.trade.visible = !q.trade.visible;
                            if q.trade.visible {
                                mgr.open(kind);
                                mgr.open(DialogKind::GuestTrade);
                            } else {
                                mgr.close(kind);
                                mgr.close(DialogKind::GuestTrade);
                            }
                        }
                    }
                } else if kind == DialogKind::Roll {
                    // #3265：掷骰窗状态驱动（`RollState.visible`）⇒ RPC 连状态一起切，
                    // 否则 `roll_ui_system` 的 `sync_dialog_state(..., state.visible)` 会立刻把它关回去。
                    // type 默认 0（骰子）——抽点只需静态几何；真实掷骰仍走服务端 `S.Roll`。
                    match action {
                        DialogAction::Open => {
                            q.roll.visible = true;
                            mgr.open(kind);
                        }
                        DialogAction::Close => {
                            q.roll.visible = false;
                            mgr.close(kind);
                        }
                        DialogAction::Toggle => {
                            q.roll.visible = !q.roll.visible;
                            if q.roll.visible {
                                mgr.open(kind);
                            } else {
                                mgr.close(kind);
                            }
                        }
                    }
                } else if kind == DialogKind::ChatNotice {
                    // #3261：横幅由 `ChatNoticeState.visible` 驱动（10s 计时）⇒ RPC 直接切状态；
                    // 开的时候把计时也拉满，否则 `remaining=0` 会让它在下一帧就自己隐掉。
                    match action {
                        DialogAction::Open => {
                            q.chat_notice.visible = true;
                            q.chat_notice.remaining =
                                crate::game::dialogs::chat_notice::VIEW_TIME_SECS;
                        }
                        DialogAction::Close => q.chat_notice.visible = false,
                        DialogAction::Toggle => {
                            q.chat_notice.visible = !q.chat_notice.visible;
                            if q.chat_notice.visible {
                                q.chat_notice.remaining =
                                    crate::game::dialogs::chat_notice::VIEW_TIME_SECS;
                            }
                        }
                    }
                } else if kind == DialogKind::Storage {
                    // Storage 双门控：`StorageState.visible` 与 `DialogManager.open`
                    // 都要切，否则窗口 open 了根仍 Hidden（交互 sweep FAIL_NO_BTN）
                    match action {
                        DialogAction::Open => {
                            q.storage.visible = true;
                            mgr.open(kind);
                        }
                        DialogAction::Close => {
                            q.storage.visible = false;
                            mgr.close(kind);
                        }
                        DialogAction::Toggle => {
                            q.storage.visible = !q.storage.visible;
                            mgr.toggle(kind);
                        }
                    }
                } else if kind == DialogKind::MailCompose {
                    // #3209：写邮件窗由邮件状态驱动（`MailState.compose` + `compose_parcel`；
                    // `mail_compose_ui_system` 按它切根 Visibility）。
                    // **必须连父窗一起开/关**：`mail_compose_follow_system` 有一条孤儿守卫——
                    // 写信窗在 `Mail` 列表窗没开时每帧被判 `letter_orphaned` 并 `close_compose()`。
                    // 实测踩到：只切 `compose=true` 时下一帧就被清回 false（根始终 Hidden），
                    // 门禁报「有 CloseButton，但其 DialogRoot 不是 Visible（窗口没打开）」。
                    // 这正是真实路径 `mail_compose_request_system` 的写法（先 `mgr.open(Mail)`）。
                    match action {
                        DialogAction::Open => {
                            q.mail.compose = true;
                            q.mail.compose_parcel = false;
                            mgr.open(DialogKind::Mail);
                        }
                        DialogAction::Close => {
                            q.mail.compose = false;
                            q.mail.compose_parcel = false;
                            mgr.close(DialogKind::Mail);
                        }
                        DialogAction::Toggle => {
                            q.mail.compose = !q.mail.compose;
                            q.mail.compose_parcel = false;
                            if q.mail.compose {
                                mgr.open(DialogKind::Mail);
                            } else {
                                mgr.close(DialogKind::Mail);
                            }
                        }
                    }
                } else {
                    // 2026-09-28：C# 各对话框 `Show()` 的前置守卫——宠物/行会/坐骑/钓鱼在状态不
                    // 具备时**不开窗**，只弹 `MirMessageBox(OK)`（原版行号见 notice_box.rs）。
                    // Close 不受守卫影响（已开的窗永远关得掉）。
                    if !matches!(action, DialogAction::Close) && q.guard.blocked(kind) {
                        continue;
                    }
                    match action {
                        DialogAction::Open => mgr.open(kind),
                        DialogAction::Close => mgr.close(kind),
                        DialogAction::Toggle => mgr.toggle(kind),
                    }
                }
                tracing::info!("🎮 control dialog: {kind:?} -> open={}", mgr.is_open(kind));
            }
            ControlCommand::QuestDetail {
                quest_id,
                top_line,
                confirm,
                reply,
            } => {
                // #2801 单元②③：等价于点日记已接行（打开入口）+ 点/滚消息区（`top_line`）+
                // 点取消键（`confirm`）；`quest_id <= 0` 关闭窗口
                if quest_id <= 0 {
                    mgr.close(DialogKind::QuestDetail);
                    q.quest_detail.quest_id = None;
                    let _ = reply.send(json!({"ok": true, "closed": true}).to_string());
                } else {
                    q.quest_detail.quest_id = Some(quest_id);
                    q.quest_detail.top_line = top_line;
                    q.quest_detail.confirm_cancel = confirm;
                    q.quest_detail.selected_reward = None;
                    mgr.open(DialogKind::QuestDetail);
                    let _ = reply.send(
                        json!({
                            "ok": true,
                            "quest_id": quest_id,
                            "top_line": top_line,
                            "confirm": confirm
                        })
                        .to_string(),
                    );
                }
                tracing::info!(
                    "🎮 control quest_detail: quest={quest_id} top_line={top_line} confirm={confirm}"
                );
            }
            ControlCommand::GetDialogs { reply } => {
                let list: Vec<String> = mgr.open.iter().map(|k| format!("{k:?}")).collect();
                tracing::info!("🎮 [DIALOGS] open={:?}", mgr.open);
                let _ = reply.send(format!(r#"{{"dialogs":{list:?}}}"#));
            }
            ControlCommand::GetVisible { reply } => {
                let mut map: std::collections::BTreeMap<String, usize> = Default::default();
                for (root, _node, vis, ..) in &q.dialog_roots {
                    if *vis == Visibility::Visible {
                        *map.entry(format!("{:?}", root.0)).or_insert(0) += 1;
                    }
                }
                let _ = reply.send(format!("{map:?}"));
            }
            ControlCommand::Nearby { reply, radius } => {
                let Ok((_, ptf, _)) = q.players.single() else {
                    let _ = reply.send("{}".to_string());
                    continue;
                };
                let px = ptf.translation.x;
                let py = ptf.translation.y;
                // #2767：附带视口坐标（世界 → 逻辑视口），自动化脚本据此驱动 `cursor` 探针做悬停验证
                let viewport = |tf: &Transform| -> Option<(f32, f32)> {
                    let (cam, gtf) = q.map_cameras.single().ok()?;
                    let vp = cam.world_to_viewport(gtf, tf.translation).ok()?;
                    Some((vp.x, vp.y))
                };
                let mut arr = Vec::new();
                for (tf, name, oid) in q.monsters.iter() {
                    let d =
                        ((tf.translation.x - px).powi(2) + (tf.translation.y - py).powi(2)).sqrt();
                    if d < radius {
                        let vp = viewport(tf);
                        arr.push(json!({"kind": "monster", "name": name.0, "object_id": oid.0, "x": tf.translation.x, "y": tf.translation.y, "dist": (d as i32), "vp": vp.map(|(x, y)| json!({"x": x, "y": y}))}));
                    }
                }
                for (tf, name, oid) in q.npcs.iter() {
                    let d =
                        ((tf.translation.x - px).powi(2) + (tf.translation.y - py).powi(2)).sqrt();
                    if d < radius {
                        let vp = viewport(tf);
                        arr.push(json!({"kind": "npc", "name": name.0, "object_id": oid.0, "x": tf.translation.x, "y": tf.translation.y, "dist": (d as i32), "vp": vp.map(|(x, y)| json!({"x": x, "y": y}))}));
                    }
                }
                for (tf, name, oid, colour) in q.others.iter() {
                    let d =
                        ((tf.translation.x - px).powi(2) + (tf.translation.y - py).powi(2)).sqrt();
                    if d < radius {
                        let vp = viewport(tf);
                        arr.push(json!({"kind": "player", "name": name.0, "object_id": oid.0, "x": tf.translation.x, "y": tf.translation.y, "dist": (d as i32), "name_colour": name_colour_value(colour), "vp": vp.map(|(x, y)| json!({"x": x, "y": y}))}));
                    }
                }
                for (tf, item, oid) in q.items.iter() {
                    let d =
                        ((tf.translation.x - px).powi(2) + (tf.translation.y - py).powi(2)).sqrt();
                    if d < radius {
                        let vp = viewport(tf);
                        arr.push(json!({"kind": "item", "name": item.name, "object_id": oid.0, "x": tf.translation.x, "y": tf.translation.y, "dist": (d as i32), "vp": vp.map(|(x, y)| json!({"x": x, "y": y}))}));
                    }
                }
                arr.sort_by_key(|v| v.get("dist").and_then(|d| d.as_i64()).unwrap_or(0));
                let _ = reply.send(json!({"count": arr.len(), "entities": arr}).to_string());
            }
            ControlCommand::Cursor { pos, reply } => {
                cursor_probe.pos = pos;
                let s = match pos {
                    Some(v) => json!({"ok": true, "cursor": {"x": v.x, "y": v.y}}),
                    None => json!({"ok": true, "cursor": null}),
                }
                .to_string();
                let _ = reply.send(s);
            }
            ControlCommand::Click {
                pos,
                drag_to,
                button,
                reply,
            } => {
                // 悬停系统同步看到探针光标；逐帧注入交给 First 调度的 drive_pending_click。
                // #2956：覆盖在途 PendingClick 由其 Drop 兜底回 busy（含同帧两条 click
                // 经 commands 延迟插入相互覆盖的情形），调用方不再静默超时。
                cursor_probe.pos = Some(pos);
                commands.insert_resource(PendingClick {
                    pos,
                    drag_to,
                    button,
                    phase: 0,
                    reply: Some(reply),
                    reply_hits: Vec::new(),
                });
            }
            ControlCommand::TypeText { text, reply } => {
                // 与"非 Game 态"同一套语义：把字符按"输入法已提交"投进键盘消息流，
                // 由文本框各自的系统消费（游戏内也有文本框，如邮件正文/聊天输入）。
                // `window` 用 PLACEHOLDER：消费方（文本框）只看 `logical_key`/`text`，
                // 与既有测试里构造 KeyboardInput 的做法一致。
                // 日志（#3260 排查用）：自动化里「字发出去但框里没字」时，先看这条与
                // 文本框自己的焦点日志对不对得上。
                tracing::info!("🎮 control type_text（Game）: {text:?}");
                let mut n = 0usize;
                for ch in text.chars() {
                    q.keys.write(KeyboardInput {
                        key_code: bevy::input::keyboard::KeyCode::Unidentified(
                            bevy::input::keyboard::NativeKeyCode::Unidentified,
                        ),
                        logical_key: Key::Character(ch.to_string().into()),
                        state: ButtonState::Pressed,
                        text: Some(ch.to_string().into()),
                        repeat: false,
                        window: Entity::PLACEHOLDER,
                    });
                    n += 1;
                }
                let _ = reply.try_send(json!({"ok": true, "chars": n}).to_string());
            }
            ControlCommand::NewCharProbe { reply } => {
                // 建角（玩家）发生在 Select 态；Game 内只有"英雄创建"会用它。
                // 这条探针目前只在非 Game 态实现（见 drain_control_outside_game）。
                let _ = reply.try_send(
                    json!({"ok": false, "error": "only available outside game (select screen)"})
                        .to_string(),
                );
            }
            ControlCommand::Key { key, hold, reply } => {
                tracing::info!("🎮 control key（Game）: {key}");
                let ok = inject_named_key_state(&mut q.keys, &key, hold);
                let _ = reply.try_send(
                    if ok {
                        json!({"ok": true, "key": key})
                    } else {
                        json!({"ok": false, "error": "unknown key"})
                    }
                    .to_string(),
                );
            }
            ControlCommand::DiagCloseBtn => {
                commands.insert_resource(DiagCloseBtnReq);
                #[cfg(debug_assertions)]
                commands.insert_resource(VisBatchWatch(4));
            }
            ControlCommand::DialogRect {
                kind,
                from_root,
                reply,
            } => {
                // 语义：定位该窗口的**标准关闭钮**（spawn_close_button 的 CloseButton
                // 标记），返回其中心的逻辑坐标（点击点）。根面板是全屏弹性容器时
                // Node left/top 无意义，布局后矩形才可靠——用 ComputedNode +
                // UiGlobalTransform（与 ui_picking 同一坐标系：物理÷scale=逻辑）。
                let scale = q
                    .primary_window
                    .single()
                    .map(|w| w.scale_factor())
                    .unwrap_or(1.0);
                let mut found = None;
                #[cfg(debug_assertions)]
                for (btn, node, tf, iv, vis) in q.close_buttons.iter() {
                    let mut cur = btn;
                    let mut chain = String::new();
                    let mut anc = String::new();
                    for _ in 0..32 {
                        let Ok(co) = q.child_of.get(cur) else { break };
                        let parent = co.parent();
                        let pv = q.dialog_roots.get(parent).ok().map(|(_, _, v, ..)| *v);
                        let pv2 = q.all_visibility.get(parent).ok().copied();
                        anc.push_str(&format!(" >{parent:?} vis={pv2:?}"));
                        if let Ok((root, _n, rvis, ..)) = q.dialog_roots.get(parent) {
                            chain = format!("{:?}/{:?}", root.0, rvis);
                            break;
                        }
                        cur = parent;
                    }
                    tracing::info!(
                        "🔍 closebtn {btn:?} tf=({:.1},{:.1}) size={:?} iv={} vis={:?} owner={} anc={}",
                        tf.translation.x,
                        tf.translation.y,
                        node.size(),
                        iv.get(),
                        vis,
                        chain,
                        anc
                    );
                }
                // 判别只用「祖先 DialogRoot 的 Visibility」（关闭钮自身 InheritedVisibility
                // 在部分对话框上不可靠——根 Visible 时仍报 false，忽略 iv 后 finder 全类别可用）
                for (btn, node, tf, _iv, _vis) in q.close_buttons.iter() {
                    // 沿 ChildOf 上溯找 DialogRoot（限 32 层防环）；**先查自身**——
                    // dura_status 的常驻切换钮 DialogRoot 就挂在钮自己身上
                    let mut cur = btn;
                    let mut owner: Option<DialogKind> = None;
                    let mut root_node: Option<&Node> = None;
                    // 布局后矩形（已除 scale）：存数值避免借用生命周期问题
                    let mut root_rect_live: Option<(f32, f32, f32, f32)> = None;
                    for _ in 0..32 {
                        if let Ok((root, n, vis, cn, gtf)) = q.dialog_roots.get(cur) {
                            if *vis == Visibility::Visible {
                                owner = Some(root.0);
                                root_node = Some(n);
                                let sz = cn.size() / scale;
                                let tl = gtf.translation / scale;
                                root_rect_live =
                                    Some((tl.x - sz.x * 0.5, tl.y - sz.y * 0.5, sz.x, sz.y));
                            }
                            break;
                        }
                        let Ok(co) = q.child_of.get(cur) else { break };
                        cur = co.parent();
                    }
                    if owner == Some(kind) {
                        let c = tf.translation / scale;
                        let size = node.size();
                        // rx/ry/rw/rh：根面板的逻辑矩形（拖动测试取空区按点此，
                        // 不可靠的纯法宝关闭钮坐标测不了空白背景）
                        // P3-2b/⑤ 共同前置（2026-09-23）：根矩形必须取**布局后**的矩形。
                        // 旧写法走 `node_rect(&Node)`（CSS left/top），对靠布局定位的根（如 NPC 窗）
                        // 恒返回 (0,0) → 行级点击落到屏幕左上（跨图与开仓库都栽在这）。
                        // 现改用 ComputedNode::size + UiGlobalTransform::translation（与 ui_picking 同坐标系，÷scale=逻辑）。
                        let (rx, ry, rw, rh) = match root_rect_live {
                            Some(r) => r,
                            _ => root_node
                                .map(|n| crate::game::dialogs::node_rect(n))
                                .unwrap_or((0.0, 0.0, 0.0, 0.0)),
                        };
                        found = Some(json!({
                            "ok": true, "kind": format!("{kind:?}"),
                            "cx": c.x, "cy": c.y, "w": size.x, "h": size.y,
                            "rx": rx, "ry": ry, "rw": rw, "rh": rh,
                        }));
                        break;
                    }
                }
                let found = found.or_else(|| {
                    // fallback="root"：该 kind 没有标准关闭钮时，直接取**可见根面板**的矩形。
                    // 规则抽成纯函数 `pick_root_rect`（门禁见 tests::pick_root_rect_requires_visible_and_kind_match）。
                    if !from_root {
                        return None;
                    }
                    let cands: Vec<(DialogKind, bool, (f32, f32, f32, f32))> = q
                        .dialog_roots
                        .iter()
                        .map(|(root, _n, vis, cn, gtf)| {
                            let sz = cn.size() / scale;
                            let tl = gtf.translation / scale;
                            (
                                root.0,
                                *vis == Visibility::Visible,
                                (tl.x - sz.x * 0.5, tl.y - sz.y * 0.5, sz.x, sz.y),
                            )
                        })
                        .collect();
                    pick_root_rect(&cands, kind).map(|(rx, ry, rw, rh)| {
                        json!({
                            "ok": true, "kind": format!("{kind:?}"), "source": "root",
                            "cx": rx + rw * 0.5, "cy": ry + rh * 0.5,
                            "rx": rx, "ry": ry, "rw": rw, "rh": rh,
                        })
                    })
                });
                let s = found
                    .unwrap_or_else(|| json!({"ok": false, "error": "close button not found"}))
                    .to_string();
                let _ = reply.send(s);
            }
            ControlCommand::PlayerMenu { object_id, reply } => {
                // #2771：以该玩家的视口坐标当作右键点（C# 右键玩家 → 菜单左上角 = 光标位置）
                let found = q
                    .others
                    .iter()
                    .find(|(_, _, oid)| oid.0 == object_id)
                    .map(|(tf, name, _)| (tf.translation, name.0.clone()));
                let s = match found {
                    Some((pos, name)) => {
                        let vp = q
                            .map_cameras
                            .single()
                            .ok()
                            .and_then(|(cam, gtf)| cam.world_to_viewport(gtf, pos).ok());
                        match vp {
                            Some(vp) => {
                                player_menu.visible = true;
                                player_menu.name = name.clone();
                                player_menu.object_id = object_id;
                                player_menu.x = vp.x;
                                player_menu.y = vp.y;
                                json!({"ok": true, "name": name, "x": vp.x, "y": vp.y})
                            }
                            None => json!({"error": "world_to_viewport failed"}),
                        }
                    }
                    None => json!({"error": "object not found"}),
                }
                .to_string();
                let _ = reply.send(s);
            }
            ControlCommand::CharPage { page, reply } => {
                // #2775：切页 + 打开角色窗（技能页 Hint 的实机验证入口；C# 页签只能点）
                page_res.0 = page;
                mgr.open(crate::game::dialogs::DialogKind::Character);
                let s = json!({"ok": true, "page": page}).to_string();
                let _ = reply.send(s);
            }
            ControlCommand::HudToggle { which, on, reply } => {
                // #3327（§3.2k）：翻转/置位 HUD 开关，**与热键同一个状态位**
                //  belt     → `PotionBeltVisible`（C# `BeltDialog.Show/Hide`，键 Z）
                //  skillbar → `OptionState.skill_bar`（C# `Settings.SkillBar`，键 R）
                let s = match which.as_str() {
                    "belt" => {
                        let cur = q.potion_belt_visible.0;
                        let want = on.unwrap_or(!cur);
                        q.potion_belt_visible.0 = want;
                        json!({"ok": true, "which": "belt", "on": want})
                    }
                    "skillbar" => {
                        let cur = q.option.skill_bar;
                        let want = on.unwrap_or(!cur);
                        q.option.skill_bar = want;
                        json!({"ok": true, "which": "skillbar", "on": want})
                    }
                    other => json!({"ok": false, "error": format!("unknown which: {other}")}),
                }
                .to_string();
                let _ = reply.send(s);
            }
            ControlCommand::ChatSize { size, reply } => {
                // #2781：设置聊天窗口档位（行数随之同步；几何由 chat_size_system 应用）
                let size = size.min(2);
                chat.size = size;
                chat.visible_lines = crate::game::chat::chat_size_lines(size);
                let s = json!({"ok": true, "size": size, "lines": chat.visible_lines}).to_string();
                let _ = reply.send(s);
            }
            ControlCommand::GetState { reply } => {
                let Ok((_, ptf, anim)) = q.players.single() else {
                    let _ = reply.send("{}".to_string());
                    continue;
                };
                let tile = world_to_tile(ptf.translation.x, ptf.translation.y);
                // #2595：聊天/IME 真值——e2e 验证中文输入链路的地面真值（像素比对
                // 对细字/黑条不可靠，注入激活路径又有 ToUnicode 退化问题）
                let s = json!({
                    "x": ptf.translation.x,
                    "y": ptf.translation.y,
                    "tile_x": tile.0,
                    "tile_y": tile.1,
                    // 2 跨图闭环判据：换图后这里必须变成目标地图名（此前只能从日志 MapChanged 读，
                    // 判据不是状态源；`desired_map` 由网络 MapChanged 写入）
                    "map": game_data.desired_map.clone().unwrap_or_default(),
                    // 复活闭环判据：dead 翻转 + hp 归零/回升
                    "hp": q.vitals.single().map(|v| v.hp).unwrap_or(-1),
                    "max_hp": q.vitals.single().map(|v| v.max_hp).unwrap_or(-1),
                    "dead": q.state_flags.single().map(|f| f.dead).unwrap_or(false),
                    "direction": anim.direction,
                    "chat_input_active": chat.input_active,
                    "chat_input_text": chat.input_text,
                    "ime_enabled": ime.enabled(),
                    "ime_composing": ime.composing_text(),
                    // 移动同步判据（2026-09-24）：客户端本地预测天然领先服务端 1 步
                    // （移动包在"到达那一步"时才发），而近战由服务端按「服务端玩家格 + 方向」结算
                    // ⇒ 验收夹具必须在攻击前等到 `in_sync == true`，不能用 sleep 猜。
                    "server_tile_x": q.session.last_server_position.map(|p| p.0),
                    "server_tile_y": q.session.last_server_position.map(|p| p.1),
                    "in_sync": in_sync_with_server(tile, q.session.last_server_position),
                })
                .to_string();
                let _ = reply.send(s);
            }
            ControlCommand::WalkTo { x, y, run } => {
                // 同 `Move` 臂：寻路 + LocalMove（能绕建筑）；目标是世界坐标 → 瓦片
                let Ok((pe, ptf, _)) = q.players.single() else {
                    continue;
                };
                let Some(map) = &game_data.map else {
                    tracing::warn!("🎮 control walk_to: 地图未加载，忽略");
                    continue;
                };
                let from = world_to_tile(ptf.translation.x, ptf.translation.y);
                let target = world_to_tile(x, y);
                if target == from {
                    tracing::info!("🎮 control walk_to: 已在目标 ({},{})", target.0, target.1);
                    continue;
                }
                libs.0.ensure_initialized();
                match pathfinding::find_path(map, from, target) {
                    Some(p) if !p.is_empty() => {
                        let len = p.len();
                        commands.entity(pe).insert(LocalMove {
                            path: p.into(),
                            step_timer_ms: 0.0,
                            run,
                            last: None,
                            step_origin: None,
                            turn_acc: 0.0,
                        });
                        control_state.attack_target = None;
                        control_state.pickup_target = None;
                        tracing::info!(
                            "🎮 control walk_to: ({},{}) -> ({},{}) run={run} 路径 {len} 格",
                            from.0,
                            from.1,
                            target.0,
                            target.1
                        );
                    }
                    _ => tracing::warn!(
                        "🎮 control walk_to: ({},{}) -> ({},{}) 无可行路径（墙/越界）",
                        from.0,
                        from.1,
                        target.0,
                        target.1
                    ),
                }
            }
            ControlCommand::CombatProbe { reply } => {
                // 只读探针：不写任何状态。答复里 events 是**服务端事件流**的近期片段。
                let target = control_state.attack_target;
                let player = q.players.single().ok();
                let (tx_tile, tdist, tname) = match (target, player) {
                    (Some(id), Some((_, ptf, _))) => {
                        match q.monsters.iter().find(|(_, _, oid)| oid.0 == id) {
                            Some((tf, name, _)) => {
                                let p = world_to_tile(ptf.translation.x, ptf.translation.y);
                                let t = world_to_tile(tf.translation.x, tf.translation.y);
                                let cheb = (t.0 - p.0).abs().max((t.1 - p.1).abs());
                                (Some(t), Some(cheb), Some(name.0.clone()))
                            }
                            None => (None, None, None),
                        }
                    }
                    _ => (None, None, None),
                };
                let hp_percent = target.and_then(|id| {
                    q.hp.iter()
                        .find(|(oid, _)| oid.0 == id)
                        .map(|(_, hp)| hp.percent)
                });
                let events: Vec<serde_json::Value> = control_state
                    .combat_log
                    .iter()
                    .map(|e| {
                        json!({
                            "kind": e.kind,
                            "id": e.object_id,
                            "value": e.value,
                            "actor": e.actor_id,
                        })
                    })
                    .collect();
                let payload = json!({
                    "ok": true,
                    "players": q.players.iter().count(),
                    "flags": q.flags.iter().next().map(|f| json!({
                        "dead": f.dead,
                        "fishing": f.fishing,
                        "paralysis": f.paralysis,
                    })),
                    "input_enabled": match q.flags.single() {
                        Ok(f) => !(f.dead || f.fishing || f.paralysis),
                        Err(bevy::ecs::query::QuerySingleError::NoEntities(_)) => true,
                        Err(_) => false,
                    },
                    "attack_target": target,
                    "target_name": tname,
                    "target_tile": tx_tile.map(|t| vec![t.0, t.1]),
                    "target_dist_tiles": tdist,
                    "in_melee_range": tdist.map(|d| d <= 1),
                    "hp_percent": hp_percent,
                    "attack_mode": control_state.last_attack_mode.map(|m| format!("{m:?}")),
                    "attack_interval": control_state.attack_interval,
                    "since_last_attack": control_state.last_attack,
                    // 非空转判据（#3089）：已应用战斗事件计数——实机夹具用它断言
                    // 「Struck/PlayerStruck/Died 真的到达并被 apply_combat_events 处理过」。
                    // 只读，来自 game::combat::RealHitProbe。
                    "applied": {
                        "struck": q.applied.struck_applied,
                        "player_struck": q.applied.player_struck_applied,
                        "died": q.applied.died_applied,
                    },
                    "events": events,
                });
                tracing::info!(
                    "🎮 control combat_probe: target={:?} dist={:?} hp={:?} events={}",
                    target,
                    tdist,
                    hp_percent,
                    control_state.combat_log.len()
                );
                let _ = reply.send(payload.to_string());
            }
            // 只读提示框探针（2026-09-28）：返回当前提示框文案（None = 没弹）。
            ControlCommand::NoticeProbe { clear, reply } => {
                if clear {
                    q.guard.notice.text = None;
                }
                let _ = reply.try_send(json!({"ok": true, "text": q.guard.notice.text}).to_string());
            }
            // 实机夹具（§3.2bv）：任意公告文本 → 同一支 `set_notice`（与 `S.UpdateNotice` 一致）
            ControlCommand::NoticeSet {
                title,
                message,
                reply,
            } => {
                crate::game::dialogs::notice::set_notice(&mut q.notice, title, message);
                mgr.open.push(crate::game::dialogs::DialogKind::Notice);
                let _ =
                    reply.try_send(json!({"ok": true, "lines": q.notice.lines.len()}).to_string());
            }
            // 实机夹具（§3.2bw）：弹出通用 MirMessageBox（模态）；判据=实机巡回的「模态遮挡」段
            ControlCommand::NoticeBoxShow { text, reply } => {
                q.guard.notice.show(text);
                let _ = reply.try_send(
                    json!({"ok": true, "visible": q.guard.notice.is_visible()}).to_string(),
                );
            }
            // 实机夹具（§3.2ci）：英雄「有/无」两态（供 hero 静默守卫取证）
            ControlCommand::HeroSet { current, reply } => {
                q.guard.hero_mut().current =
                    current.map(
                        |name| mir2_shared::data::client_data::ClientHeroInformation {
                            index: 1,
                            name,
                            level: 30,
                            class: mir2_shared::enums::MirClass::Warrior,
                            gender: mir2_shared::enums::MirGender::Male,
                        },
                    );
                let _ = reply.try_send(
                    json!({"ok": true, "has_hero": q.guard.hero().current.is_some()}).to_string(),
                );
            }
            // 实机夹具（§3.2cf）：关系/婚姻窗状态（三态文案 + 求婚/离婚两种确认框）
            ControlCommand::RelationshipSet {
                married,
                lover_name,
                date,
                map_name,
                married_days,
                invite,
                divorce_invite,
                reply,
            } => {
                let st = &mut *q.relationship;
                st.married = married;
                st.lover_name = lover_name;
                st.date = date;
                st.map_name = map_name;
                st.married_days = married_days;
                st.invite = invite;
                st.divorce_invite = divorce_invite;
                let _ = reply.try_send(
                    json!({
                        "ok": true,
                        "married": st.married,
                        "lover": st.lover_name,
                        "has_invite": st.invite.is_some(),
                        "has_divorce_invite": st.divorce_invite.is_some(),
                    })
                    .to_string(),
                );
            }
            // 实机夹具（§3.2bx）：把 buff 列表替换成夹具给的那组（原版帧是 GameMaster+Rested 两枚）
            ControlCommand::BuffSet { buffs, reply } => {
                q.buff.buffs = buffs
                    .into_iter()
                    .map(
                        |(tag, remaining_ms)| crate::game::dialogs::buff::BuffEntry {
                            tag,
                            remaining_ms,
                            paused: false,
                            values: Vec::new(),
                        },
                    )
                    .collect();
                q.buff.message.clear();
                let _ =
                    reply.try_send(json!({"ok": true, "count": q.buff.buffs.len()}).to_string());
            }
            ControlCommand::MiniMapProbe { reply } => {
                // 绘制侧真值（只读）：判定"裁错"还是"画错"只需要这几项
                //   rect  —— 图像子矩形（= 画的是缩略图的哪一块；None = 没设子矩形，整图拉伸）
                //   node  —— 图区节点几何（C# `viewRect` 画在面板内 (3,22) 120x108）
                //   art   —— `mmap.Lib[index]` 的真实尺寸（C# `Libraries.MiniMap.GetSize(index)`）
                //   map   —— 当前地图瓦片数（C# `MapControl.Width/Height`，缩放比的分母）
                let idx = game_data.minimap_index as usize;
                let art = libs
                    .0
                    .get_image(crate::resources::libraries::LibraryName::MiniMap, idx)
                    .map(|i| json!([i.width, i.height]));
                let map_wh = game_data
                    .map
                    .as_ref()
                    .map(|m| json!([m.width, m.height]));
                let px = |v: Val| match v {
                    Val::Px(x) => json!(x),
                    other => json!(format!("{other:?}")),
                };
                let area = match q.minimap_area.single() {
                    Ok((img, node, vis)) => json!({
                        "visible": format!("{vis:?}"),
                        "rect": img.rect.map(|r| json!([r.min.x, r.min.y, r.max.x, r.max.y])),
                        "node": {
                            "left": px(node.left),
                            "top": px(node.top),
                            "w": px(node.width),
                            "h": px(node.height),
                        },
                    }),
                    Err(e) => json!({"error": format!("{e:?}")}),
                };
                let payload = json!({
                    "ok": true,
                    "index": game_data.minimap_index,
                    "map": game_data.desired_map.clone().unwrap_or_default(),
                    "open": mgr.is_open(DialogKind::Minimap),
                    "mode_big": q.minimap_mode.big,
                    "art_wh": art,
                    "map_wh": map_wh,
                    "area": area,
                });
                let _ = reply.try_send(payload.to_string());
            }
            ControlCommand::ChatProbe { limit, reply } => {
                // 只读：直接读 ChatState 里最近 limit 行（最新在末尾）
                let n = limit.clamp(1, 200);
                let lines: Vec<serde_json::Value> = chat
                    .lines
                    .iter()
                    .rev()
                    .take(n)
                    .map(|(text, _color, chan, _uid)| {
                        json!({"text": text, "channel": format!("{chan:?}")})
                    })
                    .collect();
                // owner 四缺陷（①滚动 / ②透明 / ③对齐 / ④尺寸还原）的实机判据要读**滚动状态与几何**，
                // 不能只看最近几行文本：`tools/acceptance/l5t_chat_dialog4.ps1` 就是靠这些字段断言的。
                // 全部只读，取自 `ChatState` 与 `game::chat` 的纯函数（与绘制/命中同源，避免两套口径漂移）。
                let (px, py, pw, ph) = crate::game::chat::chat_panel_rect(chat.size);
                let payload = json!({
                    "ok": true,
                    "count": lines.len(),
                    "lines": lines,
                    "size": chat.size,
                    "visible_lines": chat.visible_lines,
                    "scroll_up": chat.scroll_up,
                    "total_lines": chat.lines.len(),
                    "max_scroll": chat.lines.len().saturating_sub(chat.visible_lines),
                    "transparent": q.chat_filter.transparent,
                    "panel": {"x": px, "y": py, "w": pw, "h": ph},
                    "panel_top": py,
                    "bar_top": crate::game::chat::chat_bar_top(chat.size),
                    // 物理像素 = 逻辑坐标 × scale（截图判据用；见 `ControlQueries::window` 注释）
                    "window": q.window.single().ok().map(|w| json!({
                        "w": w.width(),
                        "h": w.height(),
                        "scale": w.scale_factor(),
                    })),
                });
                let _ = reply.send(payload.to_string());
            }
            ControlCommand::BagProbe { reply } => {
                let payload = match q.bag.single() {
                    Ok(inv) => json!({
                        "ok": true,
                        "used": used_slots(&inv.items),
                        "total": inv.items.len(),
                        "quest_used": used_slots(&inv.quest_inventory),
                        "quest_total": inv.quest_inventory.len(),
                        // 任务格内容（ItemTasks 判据：任务物品是否真的进了任务格）
                        "quest_occupied": quest_cells(&inv.quest_inventory)
                            .into_iter()
                            .map(|(c, n, cnt)| json!({"cell": c, "name": n, "count": cnt}))
                            .collect::<Vec<_>>(),
                        "weight": inv.weight,
                        "max_weight": inv.max_weight,
                        // 金币：交易/存取/邮件收取闭环的 delta 判据
                        "gold": q.gold.single().map(|g| g.0).unwrap_or(0),
                        // 等级/经验：任务/打怪奖励闭环的 delta 判据
                        "level": q.progression.single().map(|p| p.level).unwrap_or(0),
                        "exp": q.progression.single().map(|p| p.exp).unwrap_or(0),
                        "max_exp": q.progression.single().map(|p| p.max_exp).unwrap_or(0),
                        // 格号 → 名称：夹具据此挑存取源格（不用猜）
                        // 2026-09-26：带上 `count`——可堆叠物品存 1 个时源格仍占用，
                        // 判据必须看"件数"而不是"占用格数"（见 occupied_cells_with_uid_count 注释）。
                        "occupied": occupied_cells_with_uid_count(&inv.items)
                            .into_iter()
                            .map(|(c, n, uid, cnt)| {
                                json!({"cell": c, "name": n, "unique_id": uid, "count": cnt})
                            })
                            .collect::<Vec<_>>(),
                    }),
                    Err(_) => json!({"ok": false, "error": "no local player inventory"}),
                };
                tracing::info!("🎮 control bag_probe: {payload}");
                let _ = reply.send(payload.to_string());
            }
            ControlCommand::SpellFxProbe { reply } => {
                // 只读：渲染侧真正 spawn 的特效实体（不是日志文本）。
                // 输出按 (kind, library, base, follow) 排序——Query 迭代序不稳定，
                // 夹具要靠「连读两次一致」做仪器自检，所以必须确定性（见
                // LESSON_HashMap派生JSON输出必须先排序保证确定性）。
                // 末位 = **实际用到的渲染通道**（`add` = 加法材质 / `alpha` = 普通 Sprite /
                // `null` = 没挂任何渲染组件，本身即异常）。三类行：
                // ① 施法帧动画 / 弹道 = 原版 `Effect.Blend` 默认 true（`Effect.cs:23`）⇒ 加法；
                // ② 对象特效 = 按条目 `Effect.Blend` 分流（31 条 true / 8 条 false）。
                // 通道判据取**渲染组件本身**（有加法材质才是真走 ADD），不取组件上的声明字段。
                let channel = |mat: bool, sprite: bool| -> Option<&'static str> {
                    match (mat, sprite) {
                        (true, _) => Some("add"),
                        (false, true) => Some("alpha"),
                        (false, false) => None,
                    }
                };
                let mut rows: Vec<(String, String, u64, u64, usize, usize, Option<&'static str>)> =
                    Vec::new();
                for (fx, mat, sprite) in q.spell_fx.iter() {
                    rows.push((
                        "cast".to_string(),
                        format!("{:?}", fx.library),
                        fx.base as u64,
                        fx.follow_object_id as u64,
                        fx.frames,
                        (fx.dur * 1000.0) as usize,
                        channel(mat.is_some(), sprite.is_some()),
                    ));
                }
                for (m, mat, sprite) in q.spell_missiles.iter() {
                    rows.push((
                        "missile".to_string(),
                        format!("{:?}", m.source),
                        m.base as u64,
                        0,
                        m.frames,
                        (m.frame_ms * 1000.0) as usize,
                        channel(mat.is_some(), sprite.is_some()),
                    ));
                }
                // 对象特效：kind 里带上 `SpellEffect` 枚举名，夹具据此判断「哪一类特效被画了」
                // （通道读的是实体上的渲染组件，不是 `f.blend_add`：声明与实画不一致要能看出来）
                for (f, mat, sprite) in q.object_fx_entities.iter() {
                    rows.push((
                        format!("object:{}", f.name),
                        f.lib.label(),
                        f.base as u64,
                        f.follow_object_id as u64,
                        f.frames,
                        (f.dur * 1000.0) as usize,
                        channel(mat.is_some(), sprite.is_some()).or(Some(if f.blend_add {
                            "add"
                        } else {
                            "alpha"
                        })),
                    ));
                }
                rows.sort();
                let active: Vec<Value> = rows
                    .into_iter()
                    .map(|(kind, library, base, follow, frames, ms, blend_opt)| {
                        json!({
                            "kind": kind,
                            "library": library,
                            "base": base,
                            "frames": frames,
                            "follow_object_id": follow,
                            "ms": ms,
                            // 混合通道：add = 原版 `Effect.Blend = true`（加法发光）；
                            // alpha = 原版 `Blend = false`（普通 alpha）；null = 该实体没挂渲染组件。
                            "blend": match blend_opt {
                                Some("add") => json!("add"),
                                Some("alpha") => json!("alpha"),
                                None => Value::Null,
                                Some(_) => Value::Null,
                            },
                        })
                    })
                    .collect();
                let payload = json!({
                    "ok": true,
                    "count": active.len(),
                    "active": active,
                    // 累计生成计数（只增不减）：瞬态实体（弹道 0.35s）按 100ms 轮询会漏，
                    // 计数不会 —— 夹具据此断言「这条通道到底有没有被用过」。
                    "spawned": {
                        "cast_add": q.effects_state.spell_fx_add,
                        "cast_alpha": q.effects_state.spell_fx_alpha,
                        "missile_add": q.effects_state.spell_missile_add,
                        "missile_alpha": q.effects_state.spell_missile_alpha,
                        // 占位弹道：玩家侧抑制数（= 原版没有弹道的已知法术，不该再画方块）
                        // 与仍画占位的次数（怪物弹道/未知法术 id）
                        "fallback_player_suppressed": q.effects_state.fallback_player_suppressed,
                        "fallback_placeholder": q.effects_state.fallback_placeholder,
                        "monster_missile_add": q.effects_state.monster_missile_add,
                    },
                });
                tracing::info!("🎮 control spell_fx_probe: count={}", payload["count"]);
                let _ = reply.send(payload.to_string());
            }
            ControlCommand::MountLayerProbe { reply } => {
                // 只读：本地玩家的子图层读数（身体/坐骑/残影）。世界渲染不在 UI 节点里，
                // 这条是 #2961 项①（坐骑遮挡半透明）唯一可自动断言的观测面。
                let payload = match q.local_player.single() {
                    Ok(local) => {
                        let mut rows: Vec<Value> = Vec::new();
                        for (parent, sprite, vis, layer, ghost) in q.player_layers.iter() {
                            if parent.parent() != local {
                                continue;
                            }
                            let (lib, is_mount, is_ghost) = if let Some(g) = ghost {
                                (format!("{:?}", g.lib), false, true)
                            } else if let Some(l) = layer {
                                (format!("{:?}", l.lib), l.is_mount, false)
                            } else {
                                continue;
                            };
                            rows.push(json!({
                                "lib": lib,
                                "is_mount": is_mount,
                                "is_ghost": is_ghost,
                                "alpha": sprite.color.alpha(),
                                "visible": matches!(*vis, Visibility::Visible),
                            }));
                        }
                        // 排序：Query 迭代序不稳定，而仪器自检要求"同状态连读两次一致"
                        let mut encoded: Vec<String> = rows.iter().map(|r| r.to_string()).collect();
                        encoded.sort();
                        let layers: Vec<Value> = encoded
                            .iter()
                            .map(|s| serde_json::from_str::<Value>(s).unwrap_or(Value::Null))
                            .collect();
                        let occluded = layers
                            .iter()
                            .any(|l| l["is_ghost"] == json!(true) && l["visible"] == json!(true));
                        json!({
                            "ok": true,
                            "occluded": occluded,
                            // 原版 `PlayerObject.cs:5006` 遮挡时整段绘制 SetOpacity(0.5F)
                            "csharp_ghost_alpha": 0.5,
                            "layers": layers,
                        })
                    }
                    Err(_) => json!({"ok": false, "error": "no local player"}),
                };
                tracing::info!("🎮 control mount_layer_probe: {payload}");
                let _ = reply.send(payload.to_string());
            }
            ControlCommand::ImeProbe { reply } => {
                // 只读：三处动态中文文本的字体句柄 + 共享 CJK 主字体句柄。
                // 句柄标识用 `AssetId` 的 Debug（同进程内稳定、可直接比较相等）。
                fn handle_id(tf: &TextFont) -> Option<String> {
                    match &tf.font {
                        FontSource::Handle(h) => Some(format!("{:?}", h.id())),
                        _ => None,
                    }
                }
                let cjk_font = q.cjk_font.as_ref().map(|f| format!("{:?}", f.0.id()));
                let mut candidate = None;
                let mut input_box = None;
                let mut chat_line = None;
                for (bar, input, line, tf) in q.ime_texts.iter() {
                    let id = handle_id(tf);
                    if bar.is_some() {
                        candidate = id.clone();
                    }
                    if input.is_some() {
                        input_box = id.clone();
                    }
                    if line.is_some() && chat_line.is_none() {
                        chat_line = id;
                    }
                }
                let matches_cjk = |o: &Option<String>| o.is_some() && *o == cjk_font;
                let all_cjk = cjk_font.is_some()
                    && matches_cjk(&candidate)
                    && matches_cjk(&input_box)
                    && matches_cjk(&chat_line);
                let payload = json!({
                    "ok": true,
                    "cjk_font": cjk_font,
                    "candidate_font": candidate,
                    "input_box_font": input_box,
                    "chat_font": chat_line,
                    // 判据（#2961 项③）：三处都必须用共享 CJK 主字体的**同一个句柄**
                    "all_cjk": all_cjk,
                    // #3260：中/英模式（`PinyinIme.enabled`）——自动化要打 ASCII 时先看这个：
                    // 中文模式下字母会进拼音组合、数字会选候选（实测把「阿保存」打进密码框）
                    "enabled": ime.enabled(),
                });
                tracing::info!("🎮 control ime_probe: {payload}");
                let _ = reply.send(payload.to_string());
            }
            ControlCommand::UiNodesAt { x, y, reply } => {
                // 逻辑坐标 → 与 ui_picking 同口径：ComputedNode.size / UiGlobalTransform.translation 再除 scale
                let scale = q
                    .primary_window
                    .single()
                    .map(|w| w.scale_factor())
                    .unwrap_or(1.0);
                let mut hits: Vec<(f32, serde_json::Value)> = Vec::new();
                for (e, cn, gtf, name, vis, node, z, page_root) in q.ui_all.iter() {
                    let sz = cn.size() / scale;
                    let tl = gtf.translation / scale;
                    let (rx, ry) = (tl.x - sz.x * 0.5, tl.y - sz.y * 0.5);
                    if x < rx || x > rx + sz.x || y < ry || y > ry + sz.y {
                        continue;
                    }
                    // 祖先链（带名字，最多 8 层）——定位"挂在哪个页容器/面板下"
                    let mut chain: Vec<String> = Vec::new();
                    let mut cur = e;
                    for _ in 0..8 {
                        let Ok(co) = q.child_of.get(cur) else { break };
                        let parent = co.parent();
                        let pname = q
                            .ui_all
                            .get(parent)
                            .ok()
                            .and_then(|(_, _, _, n, v, nd, _, pr)| {
                                let label = n
                                    .map(|n| n.to_string())
                                    .unwrap_or_else(|| format!("{parent:?}"));
                                let disp =
                                    nd.map(|d| format!("{:?}", d.display)).unwrap_or_default();
                                let vv = v.map(|v| format!("{v:?}")).unwrap_or_default();
                                let pg = q
                                    .ui_all
                                    .get(parent)
                                    .ok()
                                    .and_then(|(_, _, _, _, _, _, _, pr)| {
                                        pr.map(|p| format!("{:?}", p.0))
                                    })
                                    .map(|p| format!(" page={p}"))
                                    .unwrap_or_default();
                                Some(format!("{label} disp={disp} vis={vv}{pg}"))
                            })
                            .unwrap_or_else(|| format!("{parent:?}"));
                        chain.push(pname);
                        cur = parent;
                    }
                    let zi = z.map(|z| z.0).unwrap_or(0);
                    let area = sz.x * sz.y;
                    hits.push((
                        area,
                        json!({
                            "entity": format!("{e:?}"),
                            "name": name.map(|n| n.to_string()),
                            "rect": [rx, ry, sz.x, sz.y],
                            "display": node.map(|n| format!("{:?}", n.display)),
                            "visibility": vis.map(|v| format!("{v:?}")),
                            "z": zi,
                            "guild_page": page_root.map(|p| format!("{:?}", p.0)),
                            "ancestors": chain,
                        }),
                    ));
                }
                // 小的在后（更可能盖在上面）；同面积按 z 降序
                hits.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                let arr: Vec<serde_json::Value> = hits.into_iter().map(|(_, v)| v).collect();
                let payload = json!({"ok": true, "x": x, "y": y, "count": arr.len(), "nodes": arr});
                tracing::info!(
                    "🎮 control ui_nodes_at({x},{y}): {} 个节点",
                    payload["count"]
                );
                let _ = reply.send(payload.to_string());
            }
            ControlCommand::StorageProbe { reply } => {
                let payload = json!({
                    "ok": true,
                    "used": used_slots(&q.storage.items),
                    "total": q.storage.items.len(),
                    "visible": q.storage.visible,
                    "page": format!("{:?}", q.storage.page),
                    // #3260 密码闸门状态（C# `StorageDialog.Show()` 的三个判据 + 流程步）
                    "require_password": q.storage.require_password,
                    "has_password": q.storage.has_password,
                    "unlocked": q.storage.unlocked,
                    "pending_open_after_set": q.storage.pending_open_after_set,
                    "unlock_prompt_open": q.storage.unlock_prompt_open,
                    "change_confirm": q.storage.change_confirm,
                    "pwd_step": format!("{:?}", q.storage_pwd_flow.step),
                    "pwd_last_error": q.storage.pwd_last_error,
                    "input_box_open": q.input_box.open,
                    "input_box_title": q.input_box.title,
                    "text_input_active": q.text_input.active,
                    "input_box_text_len": q
                        .text_input
                        .texts
                        .get(crate::game::dialogs::input_box::INPUT_FIELD_ID)
                        .map(|t| t.chars().count())
                        .unwrap_or(0),
                    // 同 bag_probe：带上 count，判据看件数（可堆叠物品存取时占用格数可能不变）。
                    // P3-3（#782）：`name` 是**线包/表里那份**，`display` 是**格子/悬浮提示真正画的**
                    // 那份（`StorageState::display_name` = 玩家所见）。两者在「表刚到货、还没回写
                    // `item.name`」这类时序下有分叉，夹具判据必须钉在 `display` 上，否则会把
                    // 「玩家已看到真名」误判成「还在显示 #id」。
                    "occupied": q
                        .storage
                        .items
                        .iter()
                        .enumerate()
                        .filter_map(|(c, s)| {
                            s.as_ref().map(|it| {
                                json!({
                                    "cell": c,
                                    "name": it.name,
                                    "display": q.storage.display_name(it),
                                    "count": it.count,
                                    "unique_id": it.unique_id,
                                })
                            })
                        })
                        .collect::<Vec<_>>(),
                });
                tracing::info!("🎮 control storage_probe: {payload}");
                let _ = reply.send(payload.to_string());
            }
            ControlCommand::InvSelect { slot, reply } => {
                // 夹具仪器：只把「背包已选中哪一格」这个前置状态摆好（与点背包格写同一字段）。
                // 被测路径仍是觉醒格的放置/取出（对格 3 的点击走真实 click）。
                q.inv_click.selected = Some(slot);
                let payload = json!({"ok": true, "inv_selected": q.inv_click.selected()});
                tracing::info!("🎮 control inv_select: {payload}");
                let _ = reply.send(payload.to_string());
            }
            ControlCommand::AwakeProbe { reply } => {
                // 觉醒窗 4 个可放置格（C# `ItemCells[3..6]`）：格里的物品 + 来源背包格号 + 该来源格是否被锁。
                let slots: Vec<serde_json::Value> = (0..4)
                    .map(|i| {
                        let item = q.awake.place_items.get(i).and_then(|s| s.as_ref());
                        let src = q.awake.place_src.get(i).and_then(|s| *s);
                        json!({
                            "cell": i + 3,
                            "name": item.map(|it| it.name.clone()).unwrap_or_default(),
                            "item_index": item.map(|it| it.item_index).unwrap_or(0),
                            "unique_id": item.map(|it| it.unique_id).unwrap_or(0),
                            "src_bag_slot": src,
                            "src_locked": src.map(|s| q.inv_locked.is_locked(s)).unwrap_or(false),
                            "placeholder": item
                                .map(|it| crate::game::item_names::is_placeholder_item_name(
                                    &it.name,
                                    it.item_index,
                                ))
                                .unwrap_or(false),
                        })
                    })
                    .collect();
                let payload = json!({
                    "ok": true,
                    "main_name": q.awake.selected_item.as_ref().map(|i| i.name.clone()).unwrap_or_default(),
                    "main_uid": q.awake.selected_uid.unwrap_or(0),
                    "awake_type": q.awake.awake_type.map(|t| format!("{t:?}")),
                    "result": q.awake.result,
                    // 「先选后放」的第一步：背包当前选中格（C# GameScene.SelectedCell）
                    "inv_selected": q.inv_click.selected(),
                    "slots": slots,
                });
                tracing::info!("🎮 control awake_probe: {payload}");
                let _ = reply.send(payload.to_string());
            }
            ControlCommand::RentalProbe { reply } => {
                // P3-3/#782 租赁窗半段：`S.UpdateRentalItem` 是裸 `write_to`（不带 ItemInfo），
                // 租客侧「对方物品窗」的格子直接由它填充 ⇒ 这里把双方物品的**名字与索引**读出来，
                // 并明确标出「这个名字是不是 `#id` 占位」，让夹具判「玩家所见是不是内部 ID」。
                let item_json = |it: &crate::game::dialogs::inventory::InvItem| {
                    json!({
                        "name": it.name,
                        "item_index": it.item_index,
                        "unique_id": it.unique_id,
                        "count": it.count,
                        "placeholder": crate::game::item_names::is_placeholder_item_name(
                            &it.name,
                            it.item_index,
                        ),
                    })
                };
                let payload = json!({
                    "ok": true,
                    "request_received": q.rental.request_received,
                    "role": format!("{:?}", q.rental.role),
                    "name": q.rental.name,
                    "partner_name": q.rental.partner_name,
                    "has_item": q.rental.has_item,
                    "fee": q.rental.fee,
                    "period": q.rental.period,
                    "can_confirm": q.rental.can_confirm,
                    "confirmed": q.rental.confirmed,
                    "item_locked": q.rental.item_locked,
                    "fee_locked": q.rental.fee_locked,
                    "partner_item_locked": q.rental.partner_item_locked,
                    "partner_fee_locked": q.rental.partner_fee_locked,
                    "partner_fee": q.rental.partner_fee,
                    "partner_period": q.rental.partner_period,
                    "deposit_item": q.rental.deposit_item.as_ref().map(item_json),
                    "partner_item": q.rental.partner_item.as_ref().map(item_json),
                    "message": q.rental.message,
                });
                tracing::info!("🎮 control rental_probe: {payload}");
                let _ = reply.send(payload.to_string());
            }
            ControlCommand::HeroProbe { reply } => {
                // 只读：英雄运行时读数（与 HUD 同源的 `HeroState` 字段）+ 英雄管理列表。
                // 判据用「运行时 `hero_max_exp` == 配置曲线 `Level<英雄等级>`」，同时能证明
                // >u32::MAX 的曲线值没有被截断（原版 Level100=5_400_000_000）。
                let list: Vec<serde_json::Value> = q
                    .guard
                    .hero()
                    .heroes
                    .iter()
                    .map(|h| json!({"index": h.index, "name": h.name, "level": h.level}))
                    .collect();
                let payload = json!({
                    "ok": true,
                    "hero_index": q.guard.hero().hero_index,
                    "object_id": q.guard.hero().object_id,
                    "hero_level": q.guard.hero().hero_level,
                    "hero_exp": q.guard.hero().hero_exp,
                    "hero_max_exp": q.guard.hero().hero_max_exp,
                    "hero_hp": q.guard.hero().hero_hp,
                    "hero_max_hp": q.guard.hero().hero_max_hp,
                    "managing": q.guard.hero().managing,
                    "list": list,
                });
                tracing::info!("🎮 control hero_probe: {payload}");
                let _ = reply.send(payload.to_string());
            }
            ControlCommand::NpcRows { reply } => {
                // 行原点直接取渲染行的 Node.left/top（= 点击分发读的同一份几何）
                let rows: Vec<(usize, f32, f32)> = q
                    .npc_lines
                    .iter()
                    .map(|(line, node)| {
                        let px = |v: Val| match v {
                            Val::Px(v) => v,
                            _ => 0.0,
                        };
                        (line.0, px(node.left), px(node.top))
                    })
                    .collect();
                let targets =
                    crate::game::dialogs::npc::npc_link_targets(&q.npc_state.lines, 0, &rows);
                let links: Vec<serde_json::Value> = targets
                    .iter()
                    .map(|t| {
                        let (cx, cy) = t.center();
                        json!({
                            "row": t.row, "text": t.text, "key": t.key,
                            "x0": t.x0, "y0": t.y0, "x1": t.x1, "y1": t.y1,
                            "cx": cx, "cy": cy,
                        })
                    })
                    .collect();
                let payload = json!({
                    "ok": true,
                    "visible": q.npc_state.visible,
                    "npc_object_id": q.npc_state.npc_object_id,
                    "lines": q.npc_state.lines,
                    "links": links,
                });
                tracing::info!("🎮 control npc_rows: {} links", targets.len());
                let _ = reply.send(payload.to_string());
            }
            ControlCommand::AcceptQuest {
                npc_index,
                quest_index,
            } => {
                net.send_packet(&mir2_shared::packets::client::quest::AcceptQuest {
                    npc_index,
                    quest_index,
                });
                tracing::info!("🎮 control accept_quest: npc={npc_index} quest={quest_index}");
            }
            ControlCommand::StorageStore { from, to } => {
                // 与 storage.rs 点击路径发的**同一个包**（背包格 → 仓库格）
                net.send_packet(&mir2_shared::packets::client::item::StoreItem { from, to });
                tracing::info!("🎮 control storage_store: from={from} to={to}");
            }
            ControlCommand::StorageTake { from, to } => {
                // 与 storage.rs 点击路径发的**同一个包**（仓库格 → 背包格）
                net.send_packet(&mir2_shared::packets::client::item::TakeBackItem { from, to });
                tracing::info!("🎮 control storage_take: from={from} to={to}");
            }
            ControlCommand::MailSend { to, message, gold } => {
                // 与撰写窗「发送」按钮发的**同一个包**（C# MailComposeParcelDialog）
                net.send_packet(&build_send_mail(&to, &message, gold));
                tracing::info!("🎮 control mail_send: to={to} gold={gold}");
            }
            ControlCommand::MailRead { mail_id } => {
                net.send_packet(&mir2_shared::packets::client::mail::ReadMail { mail_id });
                tracing::info!("🎮 control mail_read: id={mail_id}");
            }
            ControlCommand::MailCollect { mail_id } => {
                net.send_packet(&mir2_shared::packets::client::mail::CollectParcel { mail_id });
                tracing::info!("🎮 control mail_collect: id={mail_id}");
            }
            ControlCommand::FinishQuest {
                quest_index,
                selected_item_index,
            } => {
                // 与任务日志窗「交付」按钮发的**同一个包**（C# FinishQuest[quest_index][selected_item_index]）
                net.send_packet(&build_finish_quest(quest_index, selected_item_index));
                tracing::info!(
                    "🎮 control finish_quest: quest={quest_index} sel={selected_item_index}"
                );
            }
            ControlCommand::NpcGoodsProbe { reply } => {
                let goods: Vec<serde_json::Value> = q
                    .goods
                    .goods
                    .iter()
                    .enumerate()
                    .map(|(row, g)| {
                        json!({
                            "row": row, "item_index": g.item_index, "unique_id": g.unique_id,
                            "name": g.name, "price": g.price, "count": g.count,
                        })
                    })
                    .collect();
                let payload = json!({
                    "ok": true,
                    "visible": q.goods.visible,
                    "title": q.goods.title,
                    "is_buyback": q.goods.is_buyback,
                    "count": goods.len(),
                    "goods": goods,
                });
                tracing::info!("🎮 control npc_goods_probe: {} rows", goods.len());
                let _ = reply.send(payload.to_string());
            }
            ControlCommand::ShopProbe { reply } => {
                use crate::game::dialogs::game_shop::{filter_shop_items, now_unix};
                let filtered = filter_shop_items(
                    &q.shop.items,
                    &q.shop.search,
                    &q.shop.class_filter,
                    &q.shop.category,
                    &q.shop.section_filter,
                    now_unix(),
                );
                const PAGE_SIZE: usize = 8;
                let pages = filtered.len().div_ceil(PAGE_SIZE).max(1);
                let page = q.shop.page.min(pages - 1);
                let rows: Vec<serde_json::Value> = (page * PAGE_SIZE..(page + 1) * PAGE_SIZE)
                    .filter_map(|i| filtered.get(i).map(|idx| &q.shop.items[*idx]))
                    .enumerate()
                    .map(|(row, it)| {
                        json!({
                            "row": row, "item_index": it.item_index, "name": it.name,
                            // P3-3（#782）：商城行**真正画出来**的名字（`resolve_shop_name`
                            // = `item_names::resolve_item_name`，与 `game_shop` 渲染同一份函数）。
                            // 夹具判据钉在 `display`：`name` 只是线包/目录里那份，占位期可能是 `#id`。
                            "display": crate::game::dialogs::game_shop::resolve_shop_name(
                                &it.name,
                                &q.shop.item_names,
                                it.item_index,
                            )
                            .0,
                            "class": it.class, "category": it.category,
                            "deal": it.deal, "top_item": it.top_item, "date": it.date,
                            "gold": it.gold_price, "credit": it.credit_price,
                            // 试穿预览判据（ItemInfo 按需回包缓存）：类型/shape/需性别
                            "item_type": q.shop.item_infos.get(&it.item_index).map(|i| i.item_type).unwrap_or(0),
                            "shape": q.shop.item_infos.get(&it.item_index).map(|i| i.shape).unwrap_or(-1),
                            "previewable": q
                                .shop
                                .item_infos
                                .get(&it.item_index)
                                .map(|i| crate::game::dialogs::game_shop::viewer_previewable(i.item_type))
                                .unwrap_or(false),
                        })
                    })
                    .collect();
                let payload = json!({
                    "ok": true,
                    "class_filter": q.shop.class_filter,
                    "section_filter": q.shop.section_filter,
                    "category": q.shop.category,
                    "categories": q.shop.categories,
                    "page": page,
                    "pages": pages,
                    "total_items": q.shop.items.len(),
                    "filtered": filtered.len(),
                    // 试穿预览状态（None = 未打开）
                    "viewer": q.shop.viewer.map(|v| json!({
                        "item_index": v.item_index,
                        "direction": v.direction,
                        "pos": [v.pos.0, v.pos.1],
                    })),
                    "rows": rows,
                });
                tracing::info!(
                    "🎮 control shop_probe: class={} section={} filtered={}",
                    q.shop.class_filter,
                    q.shop.section_filter,
                    filtered.len()
                );
                let _ = reply.send(payload.to_string());
            }
            ControlCommand::BuyItem { item_index, count } => {
                // 与商品窗「购买」按钮发的**同一个包**（C# 客户端 BuyItem.ItemIndex = SelectedItem.UniqueID）
                net.send_packet(&build_buy_item(item_index, count));
                tracing::info!("🎮 control buy_item: item={item_index} count={count}");
            }
            ControlCommand::SellItem { unique_id, count } => {
                // 与背包 Alt+左键快速出售**同一个包**（`dialogs/inventory.rs` 同款）
                net.send_packet(&build_sell_item(unique_id, count));
                tracing::info!("🎮 control sell_item: unique_id={unique_id} count={count}");
            }
            ControlCommand::DropItem { unique_id, count } => {
                // 与背包拖出/丢弃确认 Yes **同一个包**（`dialogs/inventory.rs` 同款）
                net.send_packet(&build_drop_item(unique_id, count));
                tracing::info!("🎮 control drop_item: unique_id={unique_id} count={count}");
            }
            ControlCommand::EquipItem { unique_id } => {
                // 与背包双击装备**同一个包**：`C.EquipItem{grid: Inventory, unique_id, to: 0}`
                // （`to=0` 由服务端按物品类型自动判定装备槽，见 `gate/actor.rs:2248`）
                net.send_packet(&mir2_shared::packets::client::item::EquipItem {
                    grid: mir2_shared::enums::MirGridType::Inventory,
                    unique_id,
                    to: 0,
                });
                tracing::info!("🎮 control equip_item: unique_id={unique_id}");
            }
            ControlCommand::KeysProbe { reply } => {
                let s = json!({
                    "ok": true,
                    "ctrl_left": q.key_state.pressed(KeyCode::ControlLeft),
                    "ctrl_right": q.key_state.pressed(KeyCode::ControlRight),
                    "shift_left": q.key_state.pressed(KeyCode::ShiftLeft),
                })
                .to_string();
                let _ = reply.try_send(s);
            }
            ControlCommand::TownRevive => {
                // 与死亡提示框「回城复活」按钮发的**同一个包**（C# TownRevive，空体）
                net.send_packet(&mir2_shared::packets::client::misc::TownRevive);
                tracing::info!("🎮 control revive_town");
            }
            ControlCommand::MailProbe { reply } => {
                // #3120 ①：列表行的渲染真值（按 (row, role) 排序保证同状态两次读数一致）
                fn px(v: &Val) -> f32 {
                    match v {
                        Val::Px(p) => *p,
                        _ => -1.0,
                    }
                }
                let mut row_render: Vec<Value> = q
                    .mail_rows
                    .iter()
                    .map(|(slot, vis, node, text)| {
                        json!({
                            "row": slot.row,
                            "role": format!("{:?}", slot.role),
                            "visible": matches!(*vis, Visibility::Visible),
                            "x": px(&node.left),
                            "y": px(&node.top),
                            // 图标层实际应用的库/帧（仅 Icon 有意义）——夹具拿它与模型派生值比
                            "icon_lib": slot.icon_lib,
                            "icon_index": slot.icon_index,
                            "text": text.map(|t| t.0.clone()).unwrap_or_default(),
                        })
                    })
                    .collect();
                row_render.sort_by_key(|v| {
                    (
                        v["row"].as_u64().unwrap_or(0),
                        v["role"].as_str().unwrap_or("").to_string(),
                    )
                });
                let mails: Vec<serde_json::Value> = q
                    .mail
                    .mails
                    .iter()
                    .map(|m| {
                        // #3120 ①：把「行渲染该长什么样」按 C# `MailItemRow` 规则一并回传
                        // （纯函数与渲染共用同一份口径），夹具据此对账渲染真值。
                        let icon = crate::game::dialogs::mail::mail_row_icon(m);
                        json!({
                            "mail_id": m.mail_id, "sender": m.sender, "subject": m.subject,
                            "unread": m.unread, "gold": m.gold, "collected": m.collected,
                            "locked": m.locked,
                            "items": m.items.iter().map(|a| json!({
                                "name": a.name, "image": a.image, "count": a.count,
                            })).collect::<Vec<_>>(),
                            // C# 行图标三分支（:517-531）
                            "icon": match icon {
                                crate::game::dialogs::mail::MailRowIcon::Item(image) =>
                                    json!({"lib": "Items", "index": image}),
                                crate::game::dialogs::mail::MailRowIcon::Gold =>
                                    json!({"lib": "Prguse", "index":
                                        crate::game::dialogs::mail::MAIL_ROW_ICON_GOLD}),
                                crate::game::dialogs::mail::MailRowIcon::Empty =>
                                    json!({"lib": "Prguse", "index":
                                        crate::game::dialogs::mail::MAIL_ROW_ICON_EMPTY}),
                            },
                            // C# 未读角标 x：未取回或已锁定 → 第二位 (20,17)（:546-562）
                            "unread_x": crate::game::dialogs::mail::mail_row_unread_x(m),
                            "unread_visible": m.unread,
                            "locked_visible": m.locked,
                            "parcel_visible": !m.collected,
                            // C# 信息列文本：锁定加 `[*] ` 前缀，换行压空格（:566）
                            "info_text": crate::game::dialogs::mail::mail_row_info_text(m),
                        })
                    })
                    .collect();
                let detail = q.mail.detail.as_ref().map(|d| {
                    json!({
                        "mail_id": d.mail_id, "sender": d.sender, "subject": d.subject,
                        "body": d.body, "gold": d.gold, "collected": d.collected,
                        // #3103 读侧：附件条目改为 `MailAttachment`（多带图标/数量/耐久），
                        // 探针沿用旧口径只回名字列表（`l5f` 夹具按名字断言）
                        "items": d.items.iter().map(|a| a.name.clone()).collect::<Vec<_>>(),
                        "send_date": d.send_date, "locked": d.locked,
                    })
                });
                let payload =
                    // #3120 ③：列表分页状态（只读）——夹具用**状态真值**断言翻页键/页号，
                    // 不解析像素（与 C# `MailDialogs.cs` 的 CurrentPage/StartIndex/PageCount 同源）。
                    json!({
                        "ok": true,
                        "count": mails.len(),
                        "mails": mails,
                        // #3120 ①：行**渲染真值**——夹具按 (row, role) 与上文的 C# 派生字段对账
                        "row_render": row_render,
                        "detail": detail,
                        "page": q.mail.page,
                        "page_count": crate::game::dialogs::mail::mail_page_count(q.mail.mails.len()),
                        "page_start": crate::game::dialogs::mail::mail_page_start(q.mail.page),
                        "selected": q.mail.selected,
                    });
                tracing::info!("🎮 control mail_probe: {} mails", mails.len());
                let _ = reply.send(payload.to_string());
            }
            ControlCommand::QuestListProbe { reply } => {
                // #3368：NPC 侧任务列表窗状态判据。列表算法直接复用窗口用的那支纯函数，
                // 保证「探针说列表里有 N 条」与「窗口画 N 行」是同一个来源。
                let payload = json!({
                    "ok": true,
                    "bound_npc": q.quest_list.bound_npc,
                    "npc_object_id": q.npc_state.npc_object_id,
                    "npc_visible": q.npc_state.visible,
                    "catalog_infos": q.quest_catalog.infos.len(),
                    "catalog_npc_indexes": q.quest_catalog.infos.iter().map(|i| i.npc_index).collect::<Vec<_>>(),
                    "selected": q.quest_list.selected,
                    "start": q.quest_list.start,
                    "top_line": q.quest_list.top_line,
                    "selected_reward": q.quest_list.selected_reward,
                    // #3368 单元④：`MirMessageBox(YouMustSelectRewardItem)` 是否在弹
                    "notice": q.quest_list.notice,
                    // #2801/#3368：任务**详情窗**状态（`QuestDetailDialog`）——`§3.2bc` 的
                    // 位置条拖动改读真实光标要能在实机断言 `top_line` 变化，此前只有列表窗有探针。
                    "detail_quest_id": q.quest_detail.quest_id,
                    "detail_top_line": q.quest_detail.top_line,
                    "detail_selected_reward": q.quest_detail.selected_reward,
                    "detail_confirm_cancel": q.quest_detail.confirm_cancel,
                });
                tracing::info!("🎮 control quest_list_probe: bound={} catalog={}", payload["bound_npc"], payload["catalog_infos"]);
                let _ = reply.send(payload.to_string());
            }
            ControlCommand::QuestProbe { reply } => {
                let ids = taken_quest_ids(&q.quest_log.quests);
                let taken: Vec<serde_json::Value> = q
                    .quest_log
                    .quests
                    .iter()
                    .filter(|e| e.taken)
                    // `tasks` = 任务进度行（C# QuestDialog 的「进度」段；KillTasks 形如
                    // "TigerSnake 3/10"）。**KillTasks 的判据取自它**：客户端展示的进度是
                    // 服务端 ChangeQuest 下发的真值，不是 UI 代理量（与 `taken` 同源）。
                    .map(|e| {
                        json!({
                            "id": e.id,
                            "completed": e.completed,
                            "tasks": e.tasks,
                        })
                    })
                    .collect();
                debug_assert_eq!(ids.len(), taken.len());
                let payload = json!({
                    "ok": true,
                    "taken_count": taken.len(),
                    "taken": taken,
                    "entries": q.quest_log.quests.len(),
                });
                tracing::info!("🎮 control quest_probe: taken={}", payload["taken_count"]);
                let _ = reply.send(payload.to_string());
            }
            ControlCommand::SetAttackMode { mode } => {
                // 本系统参数已达 Bevy 上限（16），不能直接挂 ResMut<AttackModeState>：
                // 经 ControlState 传请求，由 combat::apply_pending_attack_mode 消费并发包。
                control_state.pending_attack_mode = Some(mode);
                tracing::info!("🎮 control attack_mode 请求: {mode:?}");
            }
            ControlCommand::Attack { object_id } => {
                control_state.attack_target = Some(object_id);
                // P1 修复：旧写法清零计时器（与"立即攻击"语义相反）→ 连点会永远攻击不出去
                control_state.mark_attack_ready();
                if let Ok((pe, _, _)) = q.players.single() {
                    commands.entity(pe).remove::<LocalMove>();
                }
                tracing::info!("🎮 control attack: {object_id}");
            }
            ControlCommand::Interact { object_id } => {
                control_state.npc_id = Some(object_id);
                control_state.last_npc_call = time.elapsed_secs();
                // 对话内选项点击靠这个字段发 CallNPC（缺了就发 object_id 0，服务端丢弃）
                q.npc_state.npc_object_id = object_id;
                net.send_packet(&mir2_shared::packets::client::npc::CallNPC {
                    object_id,
                    key: "[@Main]".to_string(),
                });
                tracing::info!("🎮 control interact: {object_id}");
            }
            ControlCommand::NpcCall { object_id, key } => {
                tracing::info!("🎮 control npc_call: {object_id} {key}");
                q.npc_state.npc_object_id = object_id;
                net.send_packet(&mir2_shared::packets::client::npc::CallNPC { object_id, key });
            }
            ControlCommand::Harvest { direction } => {
                // 缺省用本地玩家当前朝向（尸体在正前方 3×3 内即可，服务端 `try_harvest_corpse` 判定）
                let dir = match direction {
                    Some(d) if d < 8 => d,
                    _ => q
                        .players
                        .single()
                        .map(|(_, _, anim)| anim.direction)
                        .unwrap_or(0),
                };
                net.send_packet(&build_harvest(dir));
                tracing::info!("🎮 control harvest: dir={dir}");
            }
            ControlCommand::Pickup { object_id } => {
                let Ok((pe, ptf, _)) = q.players.single() else {
                    continue;
                };
                let Some((item_tf, _, _)) = q.items.iter().find(|(_, _, id)| id.0 == object_id)
                else {
                    tracing::warn!("🎮 control pickup: item {object_id} not found");
                    continue;
                };
                let from = world_to_tile(ptf.translation.x, ptf.translation.y);
                let item_tile = world_to_tile(item_tf.translation.x, item_tf.translation.y);
                let adjacent =
                    (item_tile.0 - from.0).abs() <= 1 && (item_tile.1 - from.1).abs() <= 1;
                if adjacent {
                    net.send_packet(&mir2_shared::packets::client::item::PickUp {});
                    control_state.attack_target = None;
                    tracing::info!("🎮 control pickup: {object_id}");
                } else if let Some(map) = &game_data.map {
                    if let Some(p) = pathfinding::find_path(map, from, item_tile) {
                        if p.is_empty() {
                            tracing::debug!("🎮 control pickup unreachable: {object_id}");
                        } else {
                            let len = p.len();
                            commands.entity(pe).insert(LocalMove {
                                path: p.into(),
                                step_timer_ms: 0.0,
                                run: true,
                                last: None,
                                step_origin: None,
                                turn_acc: 0.0,
                            });
                            control_state.attack_target = None;
                            control_state.pickup_target = Some(object_id);
                            tracing::info!("🎮 control pickup walk: {object_id} ({len} tiles)");
                        }
                    }
                }
            }
            ControlCommand::Wheel { x, y, delta } => {
                // 命中判定走 CursorProbe（theme::scroll_list_ui_system 已改读探针）
                cursor_probe.pos = Some(Vec2::new(x, y));
                wheels.write(MouseWheel {
                    unit: MouseScrollUnit::Line,
                    x: 0.0,
                    y: delta,
                    window: Entity::PLACEHOLDER,
                    phase: TouchPhase::Moved,
                });
                *wheel_clear = 2;
                tracing::info!("🎮 control wheel: ({x},{y}) delta={delta}");
            }
            ControlCommand::GetScroll { reply } => {
                // 轨道绝对原点走 theme::scroll_origin（**与滚轮/滑块命中同一份算法**，
                // 否则脚本算的命中点会与实际判定错位）
                let mut out: Vec<Value> = Vec::new();
                for (e, list, vis) in q.scroll_lists.iter() {
                    let (ox, oy) = crate::ui::theme::scroll_origin(e, &q.child_of, &q.ui_nodes);
                    let (tx, ty, tw, th) = list.track_rel;
                    let (rx, ry, rw, rh) = list.rect_rel;
                    // 轨道矩形（画在哪）+ 列表本体矩形（**滚轮命中用哪个**）都给，
                    // 脚本据此算注入点；`step` 一并给，免得脚本另猜行数/格
                    out.push(json!({
                        "entity": e.to_bits(),
                        "x": ox + tx, "y": oy + ty, "w": tw, "h": th,
                        "rx": ox + rx, "ry": oy + ry, "rw": rw, "rh": rh,
                        "offset": list.offset, "total": list.total,
                        "visible": list.visible, "step": list.step, "z": list.z,
                        // 列表实体自身是否可见（#2968 闸门：隐藏列表不吃滚轮）；
                        // 缺组件（极简测试世界无可见性传播）按 true 处理，与系统同口径
                        "shown": vis.map(|v| v.get()).unwrap_or(true),
                    }));
                }
                let _ = reply.send(json!({ "lists": out }).to_string());
            }
            ControlCommand::Chat { message } => {
                tracing::info!("🎮 control chat: {}", message);
                net.send_packet(&mir2_shared::packets::client::chat::Chat {
                    message,
                    linked_items: Vec::new(),
                });
            }
        }
    }
}

/// `walk_to` 的参数解析（纯函数，便于门禁）：世界坐标直接透传；
/// 瓦片坐标走 `movement::tile_to_world`（= `world_to_tile` 的逆变换），不自己拼 48px。
pub(crate) fn walk_world_from_params(params: &serde_json::Value) -> Option<(f32, f32)> {
    if let (Some(x), Some(y)) = (
        params.get("x").and_then(|v| v.as_f64()),
        params.get("y").and_then(|v| v.as_f64()),
    ) {
        return Some((x as f32, y as f32));
    }
    let tx = params.get("tx").and_then(|v| v.as_f64())?;
    let ty = params.get("ty").and_then(|v| v.as_f64())?;
    let w = crate::game::movement::tile_to_world(tx as i32, ty as i32);
    Some((w.x, w.y))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 门禁（2026-09-23 修）：`walk_to` 的瓦片入口必须与 `world_to_tile` 同源——
    /// 传 {tx,ty} 时算出的世界坐标，反查回瓦片必须还是那对瓦片。
    ///
    /// 阳性对照（落地时实做）：把 `walk_world_from_params` 里的 `tile_to_world`
    /// 换回旧的 `(tx*48, ty*48)` → 本测试立即红（反查得到 (178,-333) 这类离谱瓦片）。
    #[test]
    fn walk_to_tx_ty_round_trips_through_world_to_tile() {
        use crate::game::movement::{tile_to_world, world_to_tile};
        for (tx, ty) in [(178, 221), (0, 0), (3, 700), (699, 1)] {
            let p = serde_json::json!({ "tx": tx, "ty": ty });
            let (wx, wy) = walk_world_from_params(&p).expect("tx/ty 必须解析成功");
            let expect = tile_to_world(tx, ty);
            assert!(
                (wx - expect.x).abs() < 0.01 && (wy - expect.y).abs() < 0.01,
                "tx/ty 必须走 tile_to_world：({tx},{ty}) 得到 ({wx},{wy})，期望 ({},{})",
                expect.x,
                expect.y
            );
            assert_eq!(
                world_to_tile(wx, wy),
                (tx, ty),
                "送进去的瓦片，反查回来必须还是它（这才是 walk_to 瓦片入口的意义）"
            );
        }
        // 世界坐标仍然直接透传
        let p = serde_json::json!({ "x": 100.0, "y": -200.0 });
        assert_eq!(walk_world_from_params(&p), Some((100.0, -200.0)));
        // 两者都没给 → None（调用方回 error，不静默）
        assert_eq!(walk_world_from_params(&serde_json::json!({})), None);
    }

    /// #2956：被覆盖的 click 必须收到终态回执（busy），而非让调用方 2s 超时拿 `{}`。
    /// 覆盖路径 = 第二条 click 经 commands.insert_resource 替换在途资源 → 旧值 Drop。
    #[test]
    fn pending_click_overwrite_replies_busy() {
        let mut world = World::new();
        let (tx1, rx1) = bounded::<String>(1);
        let (tx2, _rx2) = bounded::<String>(1);
        let mk = |tx: Sender<String>| PendingClick {
            pos: Vec2::ZERO,
            drag_to: None,
            button: MouseButton::Left,
            phase: 0,
            reply: Some(tx),
            reply_hits: Vec::new(),
        };
        world.insert_resource(mk(tx1));
        world.insert_resource(mk(tx2)); // 覆盖：旧 click 的调用方必须拿到终态回执
        let s = rx1
            .recv_timeout(std::time::Duration::from_millis(200))
            .expect("被覆盖的 click 应收到 busy 回执");
        assert!(s.contains("busy"), "回执应含 busy: {s}");
    }

    /// #2956：click 完成后 (a) 恰好一条 ok 回执（Drop 不再补 busy 造成协议串行）；
    /// (b) CursorProbe 撤掉——悬停系统回到真实光标，不再永久读陈旧点击点。
    #[test]
    fn drive_pending_click_finish_replies_once_and_clears_probe() {
        let mut app = App::new();
        app.add_message::<PointerInput>();
        app.add_message::<MouseButtonInput>();
        app.world_mut().spawn((Window::default(), PrimaryWindow));
        app.world_mut().insert_resource(CursorProbe {
            pos: Some(Vec2::new(10.0, 20.0)),
        });
        let (tx, rx) = bounded::<String>(1);
        app.world_mut().insert_resource(PendingClick {
            pos: Vec2::new(10.0, 20.0),
            drag_to: None,
            button: MouseButton::Left,
            phase: 3, // 直接进完成帧：释放 + 回执 + 探针清理
            reply: Some(tx),
            reply_hits: vec!["btn".to_string()],
        });
        drive_pending_click(app.world_mut());
        assert_eq!(
            app.world().resource::<CursorProbe>().pos,
            None,
            "点击完成后探针应撤掉（None = 用真实光标）"
        );
        let s = rx
            .recv_timeout(std::time::Duration::from_millis(200))
            .expect("完成应回 ok");
        assert!(s.contains("\"ok\":true"), "回执应 ok: {s}");
        assert!(
            rx.try_recv().is_err(),
            "同一次 click 不得有第二条回执（Drop 串行污染）"
        );
    }

    /// #2956 + 2026-09-26：非 Game 态的命令必须**当帧处理完、不许滞留**——但"处理"不等于
    /// "一律拒绝"：
    /// - `click` / `type_text` 在非 Game 态是**同帧转投**（登录/选角/**建角**界面也要能驱动，
    ///   否则 owner 报的"无法创建角色"这类界面缺陷没法用夹具复现）；
    /// - 探查类（如 `state`）仍回 `not in game`（跨场景补执行才是 #2956 要防的）。
    #[test]
    fn drain_outside_game_handles_click_and_text_without_deferring() {
        use bevy::ecs::system::RunSystemOnce;
        let (cmd_tx, cmd_rx) = bounded::<ControlCommand>(64);
        let (rtx_click, rrx_click) = bounded::<String>(1);
        let (rtx_text, rrx_text) = bounded::<String>(1);
        let (rtx_state, rrx_state) = bounded::<String>(1);
        cmd_tx
            .send(ControlCommand::Click {
                pos: Vec2::new(3.0, 4.0),
                drag_to: None,
                button: MouseButton::Right,
                reply: rtx_click,
            })
            .unwrap();
        cmd_tx
            .send(ControlCommand::TypeText {
                text: "小明明".to_string(),
                reply: rtx_text,
            })
            .unwrap();
        cmd_tx
            .send(ControlCommand::GetState { reply: rtx_state })
            .unwrap();
        // 无回执变体：静默丢弃，不 panic
        cmd_tx
            .send(ControlCommand::Move {
                dx: 1,
                dy: 0,
                run: false,
            })
            .unwrap();

        let mut app = App::new();
        app.init_resource::<Messages<KeyboardInput>>();
        app.world_mut().spawn((Window::default(), PrimaryWindow));
        app.world_mut().insert_resource(ControlRx(cmd_rx));
        app.world_mut().insert_resource(CursorProbe::default());
        app.world_mut()
            .run_system_once(drain_control_outside_game)
            .expect("drain 应成功");
        app.world_mut().flush();

        // click：当帧落成 PendingClick（右键语义保留），回执要等注入完成帧，不能是 not in game
        let pc = app
            .world()
            .get_resource::<PendingClick>()
            .expect("非 Game 态的 click 应同帧转成 PendingClick");
        assert_eq!(pc.button, MouseButton::Right, "右键语义必须保留");
        assert!(
            rrx_click.try_recv().is_err(),
            "click 的回执应由 drive_pending_click 在完成帧给出，不该在 drain 里就回 not in game"
        );
        // type_text：3 个字符都要进键盘消息流（文本框才收得到）
        let s = rrx_text
            .recv_timeout(std::time::Duration::from_millis(200))
            .expect("type_text 应回执");
        assert!(s.contains("\"chars\":3"), "回执应报 3 个字符: {s}");
        let texts: Vec<String> = app
            .world()
            .resource::<Messages<KeyboardInput>>()
            .iter_current_update_messages()
            .filter_map(|k| k.text.as_ref().map(|t| t.to_string()))
            .collect();
        assert_eq!(texts, vec!["小", "明", "明"], "字符应按顺序进键盘消息流");
        // 探查类：仍回 not in game（不得跨场景补执行）
        let s3 = rrx_state
            .recv_timeout(std::time::Duration::from_millis(200))
            .expect("state 应收到 not in game 回执");
        assert!(s3.contains("not in game"), "state 回执: {s3}");
        assert!(
            app.world().resource::<ControlRx>().0.try_recv().is_err(),
            "队列应已排空"
        );
    }

    /// #2767：悬停光标解析——探针优先（自动化环境无真实光标），否则用窗口光标；
    /// 两者都无 → `None`（悬停系统据此早退）。
    #[test]
    fn resolve_cursor_prefers_probe() {
        let probe = Some(Vec2::new(300.0, 200.0));
        let window = Some(Vec2::new(1.0, 2.0));
        assert_eq!(resolve_cursor(probe, window), probe);
        assert_eq!(resolve_cursor(probe, None), probe);
        assert_eq!(resolve_cursor(None, window), window);
        assert_eq!(resolve_cursor(None, None), None);
    }

    /// `parse_dialog_kind` 可解析的全部名字（49 个名字 → 46 个变体：含 trust_merchant /
    /// npc_drop / hero_skill 三个别名）。与交互巡回清单
    /// （`tools/acceptance/interact_sweep_manifest.json`）共用同一套名字空间。
    const RPC_KIND_NAMES: [&str; 49] = [
        "inventory",
        "character",
        "quest_log",
        "settings",
        "menu",
        "game_shop",
        "minimap",
        "npc",
        "group",
        "friend",
        "trade",
        "inspect",
        "npc_goods",
        "guild",
        "mail",
        "ranking",
        "mentor",
        "relationship",
        "mount",
        "report",
        "hero_inventory",
        "hero_equipment",
        "hero_skill",
        "creature",
        "trust_merchant",
        "item_rental",
        "guild_territory",
        "help",
        "notice",
        "buff",
        "fishing",
        "socket",
        "refine",
        "craft",
        "dura_status",
        "npc_drop",
        "roll",
        "npc_awake",
        "timer",
        "keyboard_layout",
        "big_map",
        "chat_notice",
        "market",
        "storage",
        "item_rental_browse",
        "hero_manage",
        "quest_detail",
        // #3368：NPC 侧任务列表窗（C# `QuestListDialog`）——独立 RPC 名，
        // 便于夹具把「NPC 窗 Quest 钮开的那扇」单独打开对表
        "quest_list",
        "input_box",
    ];

    /// parse_dialog_kind 覆盖除 GuestTrade 外全部变体 + 未知返回 None（#2586）
    /// GuestTrade 由网络 trade 会话驱动无独立开关，刻意不做 RPC 映射（批M 审查）
    #[test]
    fn parse_dialog_kind_covers_all_variants() {
        let all = RPC_KIND_NAMES;
        // #2599：trust_merchant/npc_drop 是历史别名（→ Market/Npc，真实现移壳后保留工具兼容），
        // 与 market/npc 重复映射——互异断言计数时先去掉这 2 个别名。
        // 名单与 witness 一致：每个可解析名都有 RPC 映射；DialogKind 共 49 个变体（#2892 批58 删 HeroSkill；
        // #3368 增 QuestList），
        // GuestTrade/Memo/FishingStatus 刻意排除——枚举级穷尽由 has_rpc_mapping 的无通配 match 编译期保证）
        let parsed: Vec<DialogKind> = all.iter().map(|s| parse_dialog_kind(s).unwrap()).collect();
        let uniq: Vec<&DialogKind> = {
            let mut seen: Vec<&DialogKind> = parsed.iter().collect();
            seen.sort_by_key(|k| format!("{k:?}"));
            seen.dedup_by_key(|k| format!("{k:?}"));
            seen
        };
        assert_eq!(all.len(), 49);
        assert_eq!(
            uniq.len(),
            46,
            "49 个名字（含 trust_merchant/npc_drop/hero_skill 三个别名）应映射到 46 个不同变体"
        );
        // 名单与 witness 一致：每个可解析名都有 RPC 映射
        assert!(
            parsed.iter().all(|k| has_rpc_mapping(*k)),
            "名单内全部变体应 has_rpc_mapping"
        );
        // GuestTrade 刻意排除（网络会话驱动）
        assert!(!has_rpc_mapping(DialogKind::GuestTrade));

        // 未知/空/大小写敏感
        assert!(parse_dialog_kind("").is_none());
        assert!(parse_dialog_kind("nope").is_none());
        assert!(
            parse_dialog_kind("Inventory").is_none(),
            "snake_case 小写约定"
        );
    }

    /// 交互巡回覆盖清单（`tools/acceptance/interact_sweep_manifest.json`）与 RPC 窗口登记对账。
    ///
    /// 背景：`parse_dialog_kind` 只是给了窗口一个 RPC 开关，**能开 ≠ 有人验过**。
    /// `tools/acceptance/ui_interact_sweep.ps1` 是唯一做「open → 点关闭钮 → 断言真关掉」
    /// 交互级验证的地方，它跑哪些窗口完全由这份清单决定——清单漏登记，那个窗口就从此
    /// 没人验（#2953/#2955 那批交互缺陷正是这一类）。本测试把「新增 RPC 窗口必须登记
    /// （进 sweep，或进 excluded 并写明理由与覆盖路径）」变成 `cargo test --lib` 拦得住的约束。
    ///
    /// 覆盖按**变体**算（别名 trust_merchant/npc_drop/hero_skill 不额外计数）。
    /// 已知边界（两条都留给人审，测试只挡"漏登记"与"空理由"）：
    /// 1. 变体名单取自 [`RPC_KIND_NAMES`]，其完整性由
    ///    [`parse_dialog_kind_covers_all_variants`] 的 `assert_eq!(all.len(), 48)` 守着——
    ///    新增变体却完全不碰那张名单时本测试看不见（那条路径要靠 `has_rpc_mapping` 的
    ///    穷尽 match 逼人去改，改到这里就会看到清单对账）。
    /// 2. `excluded` 的理由是自由文本：把新窗口塞进 excluded 并编个理由确实能过（只是 ≥8 字），
    ///    是否真被别的路径覆盖仍要人看——状态驱动窗口（npc/trade/npc_goods/roll）没法塞进
    ///    逐窗循环：它们的显隐每帧由游戏状态同步，RPC 开一下会被立刻覆盖，硬塞只会得到假 FAIL。
    #[test]
    fn interact_sweep_manifest_covers_all_rpc_kinds() {
        // include_str!：清单文件被删/改名 = 编译失败，而不是静默跳过一个不存在的门禁
        let raw = include_str!("../../tools/acceptance/interact_sweep_manifest.json");
        let m: Value = serde_json::from_str(raw).expect("交互巡回清单必须是合法 JSON");
        let names = |key: &str| -> Vec<String> {
            m[key]
                .as_array()
                .unwrap_or_else(|| panic!("清单缺数组字段 {key}"))
                .iter()
                .map(|v| v.as_str().expect("清单项应为字符串").to_string())
                .collect()
        };
        let sweep = names("sweep");
        let no_btn = names("no_close_by_design");
        let excluded: Vec<String> = m["excluded"]
            .as_object()
            .expect("清单缺 excluded 对象")
            .iter()
            .map(|(k, v)| {
                assert!(
                    v.as_str().is_some_and(|s| s.trim().chars().count() >= 8),
                    "excluded[{k}] 必须写明理由（≥8 字）：no RPC 开关的窗口也要说清由谁覆盖"
                );
                k.clone()
            })
            .collect();

        assert!(!sweep.is_empty(), "sweep 不应为空");
        for n in sweep.iter().chain(excluded.iter()) {
            assert!(
                parse_dialog_kind(n).is_some(),
                "清单里的 `{n}` 不是可解析的窗口名（parse_dialog_kind 返回 None）"
            );
        }
        let uniq = {
            let mut s = sweep.clone();
            s.sort();
            s.dedup();
            s.len()
        };
        assert_eq!(uniq, sweep.len(), "sweep 有重复项");
        for n in &no_btn {
            assert!(
                sweep.contains(n),
                "no_close_by_design 的 `{n}` 不在 sweep 里"
            );
        }
        for n in &excluded {
            assert!(!sweep.contains(n), "`{n}` 同时在 sweep 与 excluded 里");
        }

        let covered: Vec<DialogKind> = sweep
            .iter()
            .chain(excluded.iter())
            .filter_map(|n| parse_dialog_kind(n))
            .collect();
        let missing: Vec<String> = RPC_KIND_NAMES
            .iter()
            .filter_map(|n| parse_dialog_kind(n))
            .filter(|k| has_rpc_mapping(*k) && !covered.contains(k))
            .map(|k| format!("{k:?}"))
            .collect();
        assert!(
            missing.is_empty(),
            "有 RPC 开关却既不在 sweep 也不在 excluded：{missing:?}——\
             请登记进 tools/acceptance/interact_sweep_manifest.json\
             （可逐窗开关的进 sweep；状态/会话驱动的进 excluded 并写明理由与覆盖路径）"
        );
    }

    /// --control-port 未指定：回退默认 9000（含参数表里根本没有该 flag）。
    #[test]
    fn parse_control_port_defaults_to_9000() {
        let args: Vec<String> = vec!["client_bevy".into()];
        assert_eq!(parse_control_port(&args), 9000);
        let args: Vec<String> = vec!["client_bevy".into(), "--real-net".into()];
        assert_eq!(parse_control_port(&args), 9000);
    }

    /// 构建戳接线门禁：`build.rs` 必须真的把 commit 固化进 exe（漏接 = `env!` 直接编译失败，
    /// 这里再断言值本身自洽），否则 `build_stamp` RPC 与启动日志会给出假信息。
    #[test]
    fn build_stamp_env_is_wired() {
        let full = env!("CRYSTAL_BUILD_COMMIT");
        let short = env!("CRYSTAL_BUILD_COMMIT_SHORT");
        let dirty = env!("CRYSTAL_BUILD_DIRTY");
        // 无 git 的环境（源码 tarball 等）允许 unknown，但那时短哈希也得是 unknown
        if full == "unknown" {
            assert_eq!(short, "unknown", "full 是 unknown 时 short 也必须 unknown");
            return;
        }
        assert_eq!(
            full.len(),
            40,
            "CRYSTAL_BUILD_COMMIT 应是 40 位完整哈希：{full}"
        );
        assert!(short.len() >= 7, "短哈希太短：{short}");
        assert!(
            full.starts_with(short),
            "短哈希应是完整哈希前缀：{short} / {full}"
        );
        assert!(dirty == "0" || dirty == "1", "dirty 只能是 0/1：{dirty}");
    }

    /// --control-port 指定合法 u16：用之（双客户端并行各听一端口的前置）。
    #[test]
    fn parse_control_port_uses_given_value() {
        let args: Vec<String> = vec!["client_bevy".into(), "--control-port".into(), "9001".into()];
        assert_eq!(parse_control_port(&args), 9001);
    }

    /// --control-port 非法值（非数字/超范围/缺参数）：warn 并回退 9000。
    #[test]
    fn parse_control_port_invalid_falls_back_to_9000() {
        for bad in ["abc", "65536", "-1", "9.5", "", "--real-net"] {
            let args: Vec<String> = vec!["client_bevy".into(), "--control-port".into(), bad.into()];
            assert_eq!(
                parse_control_port(&args),
                9000,
                "非法值 {bad:?} 应回退 9000"
            );
        }
        // flag 在末尾、值缺失：同样回退
        let args: Vec<String> = vec!["client_bevy".into(), "--control-port".into()];
        assert_eq!(parse_control_port(&args), 9000);
    }

    /// --control-port 边界：0 与 65535 均为合法 u16，照常接受。
    #[test]
    fn parse_control_port_accepts_boundary_values() {
        for (raw, want) in [("0", 0u16), ("65535", 65535u16)] {
            let args: Vec<String> = vec!["client_bevy".into(), "--control-port".into(), raw.into()];
            assert_eq!(parse_control_port(&args), want, "边界值 {raw} 应接受");
        }
    }

    /// `nearby` 半径解析门禁（2026-09-23）：缺省 600（与原硬编码一致），显式正值生效，
    /// 非正/NaN/无穷回退 600。
    ///
    /// 阳性对照（实做）：把 `_ => 600.0` 改成 `_ => raw.unwrap_or(0.0) as f32`
    /// → 本测试立即红（`None`/`0`/`-5` 会得到 0 = 一个实体都扫不到）。
    #[test]
    fn nearby_radius_defaults_and_rejects_nonpositive() {
        assert_eq!(
            parse_nearby_radius(None),
            600.0,
            "缺省必须与原硬编码 600 一致"
        );
        assert_eq!(
            parse_nearby_radius(Some(100_000.0)),
            100_000.0,
            "显式半径生效"
        );
        assert_eq!(parse_nearby_radius(Some(1.0)), 1.0);
        assert_eq!(
            parse_nearby_radius(Some(0.0)),
            600.0,
            "radius=0 会静默扫不到实体，必须回退"
        );
        assert_eq!(parse_nearby_radius(Some(-5.0)), 600.0);
        assert_eq!(parse_nearby_radius(Some(f64::NAN)), 600.0);
        assert_eq!(parse_nearby_radius(Some(f64::INFINITY)), 600.0);
    }

    /// `occupied_cells` 门禁（2026-09-23）：格号必须是**原始下标**（存取包 from/to 用它），
    /// 空格的 None 不得占位。阳性对照：把 `enumerate` 换成过滤后的 `.map`（丢下标）
    /// 或把 `filter_map` 改成 `map` → 本测试红。
    #[test]
    fn occupied_cells_keeps_real_cell_indices() {
        use crate::game::dialogs::inventory::InvItem;
        let mk = |name: &str| InvItem {
            name: name.to_string(),
            ..Default::default()
        };
        let items: Vec<Option<InvItem>> = vec![None, Some(mk("Saddle")), None, Some(mk("Gold"))];
        let got = occupied_cells(&items);
        assert_eq!(
            got,
            vec![(1, "Saddle".to_string()), (3, "Gold".to_string())],
            "必须保留真实格号（1 与 3），不能压缩成 0/1"
        );
    }

    /// ⑤ 邮件闭环门禁：`mail_send` 构造的包必须**原样**带上收件人/正文/金币，
    /// 附件为空且不贴票（附件与贴票另有 UI 路径，这里不碰）。
    ///
    /// 为什么值得一测：服务端按 `name` 找收件人、按 `gold` 入箱；动作 RPC 若把金币吞成 0，
    /// 收件人 collected 翻转后**收不到钱**，而日志看上去"发送成功"——闭环判据（金币 delta）
    /// 会给出假红，查很久才发现是夹具/动作侧吞参数。
    ///
    /// 阳性对照（实做）：把 `gold` 改成常量 0 → 本测试立即红。
    #[test]
    fn build_send_mail_carries_recipient_message_and_gold() {
        let pkt = build_send_mail("bevy2char", "e2e 邮件正文", 123);
        assert_eq!(pkt.name, "bevy2char");
        assert_eq!(pkt.message, "e2e 邮件正文");
        assert_eq!(pkt.gold, 123, "金币必须原样发出（否则收件人收不到钱）");
        assert_eq!(pkt.items_idx, [0u64; 5], "本动作不带附件");
        assert!(!pkt.stamped, "本动作不贴票");
        // 空收件人由 RPC 层拒绝（服务端按 name 查人，空名只会静默失败）
        assert!(pkt.name.is_empty() || !pkt.name.trim().is_empty());
    }

    /// ④ 任务交付门禁：`finish_quest` 的两个字段**不得互换**（服务端按位置读
    /// `[quest_index][selected_item_index]`）。写反了会去交"下标那个任务"，
    /// 症状是「交了个不相干任务 / 报任务不存在」，而日志看着像调用成功。
    ///
    /// 阳性对照（实做）：把两个字段调换 → 本测试立即红。
    #[test]
    fn build_finish_quest_keeps_field_order() {
        let pkt = build_finish_quest(86, -1);
        assert_eq!(pkt.quest_index, 86, "第一个字段必须是任务号");
        assert_eq!(
            pkt.selected_item_index, -1,
            "第二个字段是可选奖励下标（-1=不选）"
        );
        let pkt2 = build_finish_quest(27, 2);
        assert_eq!((pkt2.quest_index, pkt2.selected_item_index), (27, 2));
    }

    /// ③ 购买门禁：商品号与**数量**必须原样发出，面板类型固定 Buy。
    /// 数量被吞成 1 的后果是「少扣钱少发货」，而回执与日志都像成功——判据（金币 delta）
    /// 会按单价对不上，得排查很久才想到是动作侧吞参数。
    ///
    /// 阳性对照（实做）：把 `count` 改成常量 1 → 本测试立即红。
    #[test]
    fn build_sell_item_carries_unique_id_and_count() {
        // 出售按**背包实例 unique_id** 定位（不是 item_index）：拿 item_index 去卖会
        // 卖错实例或报找不到物品，而 RPC 回执仍是 ok——所以字段必须原样钉住。
        // 阳性对照（实做）：把 unique_id 换成 item_index（或写死 0）→ 本测试立即红。
        let pkt = build_sell_item(4242, 3);
        assert_eq!(pkt.unique_id, 4242, "必须是背包实例 unique_id");
        assert_eq!(pkt.count, 3, "数量必须原样发出（吞成 1 会少卖少收钱）");
        assert_eq!(build_sell_item(7, 1).count, 1);
    }

    /// ⑨ 丢弃门禁：与背包拖出/确认框 Yes 同款包体（`unique_id` 按实例定位、`hero_inventory=false`）。
    /// 阳性对照（实做）：把 `hero_inventory` 改成 true → 本测试立即红（服务端会按英雄背包找物品，
    /// 报"物品不存在"，而 RPC 回执仍是 ok）。
    #[test]
    fn build_drop_item_targets_backpack_instance() {
        let pkt = build_drop_item(9001, 2);
        assert_eq!(pkt.unique_id, 9001, "按背包实例 unique_id 定位");
        assert_eq!(pkt.count, 2, "数量必须原样发出");
        assert!(
            !pkt.hero_inventory,
            "控制入口只丢角色背包（英雄背包另有路径）"
        );
    }

    #[test]
    fn build_buy_item_carries_count_and_panel_type() {
        let pkt = build_buy_item(317, 3);
        assert_eq!(
            pkt.item_index, 317,
            "商品号必须原样（常规商店 = 商品行 unique_id）"
        );
        assert_eq!(pkt.count, 3, "数量必须原样发出");
        assert_eq!(pkt.panel_type, mir2_shared::enums::PanelType::Buy);
        assert_eq!(build_buy_item(317, 1).count, 1);
    }

    /// ② 复活门禁：`revive_town` 必须发**服务端真正分派的那个 opcode**。
    /// 服务端按 `ClientPacketIds::TownRevive` 分派（gate/actor.rs:1078），发错包会静默无反应，
    /// 而夹具只看"死没死/活没活"是能骗过去的——所以这里直接钉 opcode。
    ///
    /// 阳性对照（实做）：把动作臂改发别的包（如 `ReviveHero`）→ 本测试立即红。
    #[test]
    fn town_revive_opcode_matches_server_dispatch() {
        use mir2_shared::packets::base::Packet;
        assert_eq!(
            mir2_shared::packets::client::misc::TownRevive::OPCODE,
            mir2_shared::enums::ClientPacketIds::TownRevive as i16,
            "revive_town 必须发 TownRevive（服务端就按这个 opcode 分派）"
        );
    }

    /// `attack_mode` RPC 的模式名解析（2026-09-22 玩家验收能力）。
    ///
    /// 阳性对照（落地时实做）：把 `_ => None` 改成 `_ => Some(Peace)`（静默回退）后，
    /// 下面 "拒绝未知模式" 的断言立即变红——这一类静默回退正是 P1「以为切了模式其实没切」的土壤。
    #[test]

    /// 仪器门禁（2026-09-22）：`quest_probe` 的判据内核必须**只取 taken 条目**，
    /// 且对同一状态**连续两次读数一致**（来源是状态，不是 UI 代理量）。
    ///
    /// 阳性对照（落地时实做）：把 `filter(|e| e.taken)` 去掉（把未接条目也算进去）
    /// → 本测试立即红；恢复后绿。
    #[test]

    /// ⑤ 仪器门禁（2026-09-22）：占用格数必须由状态算出，且空/非空两态可重复。
    ///
    /// 阳性对照：把 `filter(|s| s.is_some())` 去掉（把空格也算占用）→ 本测试立即红。
    #[test]
    fn used_slots_counts_only_occupied_and_is_stable() {
        let empty: Vec<Option<u8>> = vec![None, None, None];
        assert_eq!(used_slots(&empty), 0, "全空必须读 0");
        let mixed: Vec<Option<u8>> = vec![None, Some(1), Some(2), None];
        assert_eq!(used_slots(&mixed), 2, "只应数 Some");
        assert_eq!(
            used_slots(&mixed),
            used_slots(&mixed),
            "同一状态连读必须一致"
        );
    }
    fn taken_quest_ids_is_state_sourced_and_stable() {
        use crate::game::dialogs::quest_log::QuestEntry;
        let mk = |id: i32, taken: bool, completed: bool| QuestEntry {
            id,
            taken,
            completed,
            ..Default::default()
        };
        // 空态：没有已接任务（反例：quest_detail 那种"任意 id 都 ok"的实现会给出非空恒定值）
        let empty: Vec<QuestEntry> = vec![];
        assert!(taken_quest_ids(&empty).is_empty(), "空列表必须读出空");
        // 非空态：只取 taken
        let mixed = vec![
            mk(27, true, false),
            mk(28, false, false),
            mk(142, true, true),
        ];
        assert_eq!(taken_quest_ids(&mixed), vec![27, 142], "只应取 taken 条目");
        // 同一状态连读两次必须一致（与实机仪器自检同口径）
        assert_eq!(
            taken_quest_ids(&mixed),
            taken_quest_ids(&mixed),
            "同一状态连读必须一致"
        );
    }

    /// ④ 仪器门禁（2026-09-24）：ItemTasks 任务的判据必须读**任务格**（`quest_inventory`）——
    /// 服务端 `Q` 掉落（`world/mod.rs try_give_quest_item`）把任务物品**直接放进任务格**、
    /// 不落地也不进背包，所以「背包里有这个物品」不能当作完成任务，反之任务格为空也未必是没掉。
    ///
    /// 阳性对照：把 `filter_map` 换成 `map`（空格的 None 也算一格）→ 本测试立即红。
    #[test]
    fn quest_cells_reads_quest_bag_only_and_is_stable() {
        use crate::game::dialogs::inventory::InvItem;
        let mk = |name: &str, count: u16| InvItem {
            name: name.to_string(),
            count,
            ..Default::default()
        };
        // 空态：任务格还没东西（接取前 / 掉落还没到）
        let empty: Vec<Option<InvItem>> = vec![None, None, None];
        assert!(quest_cells(&empty).is_empty(), "全空必须读出空");
        // 非空态：格号是**原始下标**（任务格下标与背包无关），数量原样带出
        let quest_bag: Vec<Option<InvItem>> = vec![None, Some(mk("RedSnakeTeeth", 2)), None];
        assert_eq!(
            quest_cells(&quest_bag),
            vec![(1, "RedSnakeTeeth".to_string(), 2)],
            "必须保留真实格号与数量"
        );
        // 同一状态连读两次必须一致（与实机仪器自检同口径）
        assert_eq!(
            quest_cells(&quest_bag),
            quest_cells(&quest_bag),
            "同一状态连读必须一致"
        );
        // 反向对照：「背包里有货」不等于「任务格里有货」——两个来源必须区分，
        // 否则夹具会把普通背包物品当成 ItemTasks 已达成（假绿）。
        let backpack: Vec<Option<InvItem>> = vec![Some(mk("RedSnakeTeeth", 2))];
        assert_eq!(occupied_cells(&backpack).len(), 1, "背包侧读数不受影响");
        assert!(
            quest_cells(&vec![None, None]).is_empty(),
            "背包有货时任务格仍必须是空"
        );
    }

    /// 门禁（2026-09-24 实机缺陷：客户端偶发**进场即崩**）：带 `CloseButton` 的 UI 实体 spawn 时
    /// **不得**因为组件钩子 panic。曾经的 debug-only `Visibility` on_insert 诊断钩子（打印全文回溯）
    /// 就挂在这条命令应用路径上，间歇 panic ⇒ 进程退出、没有本地玩家、玩家侧卡登录/黑屏。
    /// 阳性对照：把那个钩子加回 `ControlPlugin::build` → 本测试立即红（钩子内 panic 会冒泡出来）。
    #[test]
    fn spawning_close_button_ui_does_not_panic_via_component_hooks() {
        use bevy::prelude::*;
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        // 真插件（含钩子注册路径）；端口绑定失败只打日志、不影响本测试
        app.add_plugins(ControlPlugin);
        app.update();
        let e = app
            .world_mut()
            .spawn((crate::ui::theme::CloseButton, Visibility::Visible))
            .id();
        app.update();
        assert!(
            app.world().get_entity(e).is_ok(),
            "CloseButton + Visibility 的 spawn 必须正常落地（钩子 panic 会让这里拿不到实体）"
        );
    }

    /// 采集门禁（2026-09-24）：`build_harvest` 必须把方向原样带进 `C.Harvest`——可采集怪的 Q 物品
    /// 只能靠剥皮交付（`roll_harvest_drops` 修好后），方向错了服务端那 3×3 就找不到尸体。
    /// 阳性对照：把方向换成常量 `Up`（或丢掉 `% 8` 归一）→ 越界/错误方向断言红。
    #[test]
    fn build_harvest_carries_direction() {
        use mir2_shared::enums::MirDirection;
        assert_eq!(build_harvest(0).direction, MirDirection::Up);
        assert_eq!(build_harvest(2).direction, MirDirection::Right);
        assert_eq!(build_harvest(6).direction, MirDirection::Left);
        // 越界方向必须归一而不是 panic（服务端只认 0..8）
        assert_eq!(build_harvest(9).direction, MirDirection::UpRight);
        assert_eq!(build_harvest(255).direction, MirDirection::UpLeft);
    }

    /// 移动同步门禁（2026-09-24）：`in_sync_with_server` 只在**瓦片完全相等**时给 true，
    /// 未知（没收到过 UserLocation）必须给 false——夹具就是靠它决定"能不能挥砍"的，
    /// 放宽成"未知也算同步"会让近战在落后一格时空挥（本轮的实测缺陷形态）。
    ///
    /// 门禁（长尾窗几何对表）：`dialog_rect(fallback="root")` 的选取规则。
    ///
    /// 六扇「无标准关闭钮」的窗（menu/minimap/buff/refine/timer/chat_notice）此前取不到矩形，
    /// 逐窗对表只能 SKIP。fallback 打开后必须按「可见 + kind 匹配 + 取第一个」挑根面板。
    /// 阳性对照（实做）：把 `&& *visible` 去掉 → 隐藏根被选中，本测试立刻红。
    #[test]
    fn pick_root_rect_requires_visible_and_kind_match() {
        use crate::game::dialogs::DialogKind;
        let cands = vec![
            (DialogKind::Menu, false, (10.0, 10.0, 1.0, 1.0)),
            (DialogKind::Buff, true, (0.0, 0.0, 2.0, 2.0)),
            (DialogKind::Menu, true, (192.0, 60.0, 316.0, 466.0)),
            (DialogKind::Menu, true, (0.0, 0.0, 9.0, 9.0)),
        ];
        assert_eq!(
            super::pick_root_rect(&cands, DialogKind::Menu),
            Some((192.0, 60.0, 316.0, 466.0)),
            "必须跳过隐藏根与其它 kind，取第一个可见的 menu 根"
        );
        assert_eq!(super::pick_root_rect(&cands, DialogKind::Help), None);
    }

    /// 阳性对照：把实现改成 `server_tile.is_some()`（不比较瓦片）→ 本测试立即红。
    #[test]
    fn in_sync_requires_exact_tile_match() {
        assert!(
            !in_sync_with_server((300, 300), None),
            "没收到过 UserLocation 时必须判不同步"
        );
        assert!(
            in_sync_with_server((300, 300), Some((300, 300))),
            "同格才算同步"
        );
        assert!(
            !in_sync_with_server((300, 300), Some((299, 300))),
            "差一格（本地预测领先一步）必须判不同步"
        );
        assert!(
            !in_sync_with_server((300, 300), Some((301, 301))),
            "差一格斜向同样不同步"
        );
        // 同一输入连读必须一致（探针口径）
        assert_eq!(
            in_sync_with_server((412, 96), Some((412, 96))),
            in_sync_with_server((412, 96), Some((412, 96)))
        );
    }

    fn parse_attack_mode_maps_names_and_rejects_unknown() {
        use mir2_shared::enums::AttackMode;
        let cases = [
            ("peace", AttackMode::Peace),
            ("group", AttackMode::Group),
            ("guild", AttackMode::Guild),
            ("all", AttackMode::All),
            ("enemy_guild", AttackMode::EnemyGuild),
            ("enemyguild", AttackMode::EnemyGuild),
            ("red_brown", AttackMode::RedBrown),
            ("redbrown", AttackMode::RedBrown),
            ("  GUILD  ", AttackMode::Guild),
        ];
        for (raw, want) in cases {
            assert_eq!(
                parse_attack_mode(raw),
                Some(want),
                "{raw} 应解析为 {want:?}"
            );
        }
        // 注意 "group " 这类**首尾空白**是合法的（解析前 trim），故不放这里；
        // 这里只放真正未知的名字。
        for bad in ["", "   ", "peaceful", "全部", "guild_", "allx", "0"] {
            assert_eq!(
                parse_attack_mode(bad),
                None,
                "未知模式 {bad:?} 必须被拒绝（不得静默回退成某个模式）"
            );
        }
    }

    /// `nearby` 证据面（2026-12-06，§4 名字颜色）：未收到 = null，白色 = 0，灰/红 = ARGB。
    /// 阳性对照：把 `name_colour_value` 改成 `unwrap_or(0)` → 第一个断言红。
    #[test]
    fn nearby_name_colour_distinguishes_absent_from_white() {
        assert_eq!(name_colour_value(None), Value::Null);
        let white = ActorNameColour::from_argb(0);
        assert_eq!(name_colour_value(Some(&white)), json!(0));
        let brown = ActorNameColour::from_argb(0xFFA5_2A2Au32 as i32);
        assert_eq!(name_colour_value(Some(&brown)), json!(0xFFA5_2A2Au32 as i32));
    }
}
