// ============================================================================
// 网络模块（M5：mock 打通流程；M7：真实 TCP 接入 ServerRust）
// ============================================================================

pub mod codec;
pub mod mock;
pub mod packets;
pub mod server_event;
pub mod tcp;
use packets::handle_packet;
mod reconnect;
mod wire;
mod wire2;

use reconnect::setup_network;
pub use reconnect::NetServerAddr;
pub use wire::*;
pub use wire2::*;

use bevy::ecs::system::SystemParam;
use bevy::prelude::*;
use crossbeam_channel::{Receiver, Sender};
use mir2_shared::enums::ServerPacketIds;
use mir2_shared::packets::base::{Packet, PacketHeader};
use mir2_shared::SelectInfo;
use server_event::ServerEvent;
use std::path::Path;

use crate::game::combat::CombatEvent;
use crate::game::dialogs::inventory::InvItem;
use crate::game::effects::PendingEffect;
use crate::game::movement::NetMotion;
use crate::game::player_control::ControlState;
use crate::map_renderer::GameData;
use crate::scenes::AppState;
use crate::ui::login::AuthFeedback;

/// 网络模式（M7：--real-net 走真实 TCP，默认 mock 便于离线开发）
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum NetworkMode {
    #[default]
    Mock,
    Real,
}

/// 从 config.ini 读取网络配置（ServerAddr / UseMock / 记住的账号）
pub struct RuntimeConfig {
    pub server_addr: String,
    pub use_mock: bool,
    pub saved_account: String,
}

pub fn load_runtime_config() -> RuntimeConfig {
    let mut cfg = RuntimeConfig {
        server_addr: "127.0.0.1:7000".to_string(),
        use_mock: true,
        saved_account: String::new(),
    };
    // config.ini 优先：工作目录，其次 crate 根
    let mut content = std::fs::read_to_string("config.ini").ok();
    if content.is_none() {
        content =
            std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("config.ini")).ok();
    }
    let Some(content) = content else { return cfg };
    let mut section = String::new();
    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let value = v.trim();
        if section.eq_ignore_ascii_case("Network") {
            if key.eq_ignore_ascii_case("ServerAddr") && !value.is_empty() {
                cfg.server_addr = value.to_string();
            } else if key.eq_ignore_ascii_case("UseMock") {
                cfg.use_mock = matches!(
                    value.to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "y" | "on"
                );
            }
        } else if section.eq_ignore_ascii_case("Login") && key.eq_ignore_ascii_case("Account") {
            cfg.saved_account = value.to_string();
        }
    }
    cfg
}

/// 网络模式资源（Startup 时由命令行参数决定）
#[derive(Resource)]
pub struct NetMode(pub NetworkMode);

/// 解析网络模式：--real-net [addr] 走真实 TCP；--mock 强制 mock（默认）
fn resolve_net_mode() -> (NetworkMode, String) {
    let runtime = load_runtime_config();
    let args: Vec<String> = std::env::args().collect();
    let mut addr = runtime.server_addr.clone();
    let mut real = !runtime.use_mock;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--real-net" => {
                real = true;
                // 可选下一个参数作为地址
                if let Some(next) = args.get(i + 1) {
                    if !next.starts_with("--") && next.contains(':') {
                        addr = next.clone();
                        i += 1;
                    }
                }
            }
            "--mock" => real = false,
            _ => {}
        }
        i += 1;
    }
    if real {
        tracing::info!("🌐 网络模式: 真实 TCP -> {}", addr);
        (NetworkMode::Real, addr)
    } else {
        tracing::info!("🌐 网络模式: Mock（本地模拟服务器，--real-net 切换真实 TCP）");
        (NetworkMode::Mock, addr)
    }
}

/// 网络状态
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum NetState {
    #[default]
    Offline,
    LoggingIn,
    Select,
    InGame,
}

/// 网络连接资源（#66 拆分：只保留连接/传输职责）
#[derive(Resource)]
pub struct NetConnection {
    /// 发往服务器的内层包（PacketHeader+body）
    pub to_server: Option<Sender<Vec<u8>>>,
    /// Mock 模式：从服务器接收的外帧编码字节
    pub from_server: Option<Receiver<Vec<u8>>>,
    /// 真实 TCP 模式：服务器事件（完整内层包 / 断线）
    pub tcp_events: Option<Receiver<tcp::TcpEvent>>,
    pub mode: NetworkMode,
    pub state: NetState,
    /// 与服务器断开的原因
    pub disconnected: Option<String>,
    /// ClientVersion 的 16 字节版本哈希（服务端 CheckVersion 时需匹配）
    pub client_version_hash: [u8; 16],
    /// 是否已发送 ClientVersion（每次连接只发一次）
    pub client_version_sent: bool,
    /// M58 自动重连：断线后自动重连并重新登录（默认开启）
    pub auto_reconnect: bool,
    /// 是否处于自动重连流程
    pub reconnecting: bool,
    /// 重连倒计时（秒）
    pub reconnect_timer: f32,
    /// 重连延迟（指数退避，2→4→8...最大 30 秒）
    pub reconnect_delay: f32,
    /// 重连尝试次数
    pub reconnect_attempts: u32,
    /// 最近登录凭据（send_packet 捕获 Login 包，自动重连用）
    pub saved_login: std::sync::Arc<std::sync::Mutex<Option<(String, String)>>>,
    /// 最近选择的角色下标（自动重连后自动进游戏）
    pub saved_character: std::sync::Arc<std::sync::Mutex<Option<i32>>>,
}

impl Default for NetConnection {
    fn default() -> Self {
        Self {
            to_server: None,
            from_server: None,
            tcp_events: None,
            mode: NetworkMode::Mock,
            state: NetState::Offline,
            disconnected: None,
            client_version_hash: [0u8; 16],
            client_version_sent: false,
            auto_reconnect: true,
            reconnecting: false,
            reconnect_timer: 0.0,
            reconnect_delay: 2.0,
            reconnect_attempts: 0,
            saved_login: std::sync::Arc::new(std::sync::Mutex::new(None)),
            saved_character: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }
}

impl NetConnection {
    /// 发送客户端包（serialize 内层 → 发送）
    /// M58：顺带捕获 Login/StartGame 用于自动重连
    pub fn send_packet<P: Packet + 'static>(&self, packet: &P) {
        if let Some(login) = (packet as &dyn std::any::Any)
            .downcast_ref::<mir2_shared::packets::client::account::Login>()
        {
            if let Ok(mut g) = self.saved_login.lock() {
                *g = Some((login.account_id.clone(), login.password.clone()));
            }
        }
        if let Some(start) = (packet as &dyn std::any::Any)
            .downcast_ref::<mir2_shared::packets::client::account::StartGame>()
        {
            if let Ok(mut g) = self.saved_character.lock() {
                *g = Some(start.character_index);
            }
        }
        if let Some(tx) = &self.to_server {
            let mut inner = Vec::new();
            if mir2_shared::packets::base::serialize_packet(&mut inner, packet).is_ok() {
                tracing::debug!("📤 send_packet opcode={} len={}", P::OPCODE, inner.len());
                let _ = tx.send(inner);
            }
        }
    }
}

/// 会话状态（#66 拆分：角色列表/选中/本地玩家/位置同步等非传输职责）
#[derive(Resource, Default)]
pub struct SessionState {
    /// 角色列表（LoginSuccess 携带）
    pub characters: Vec<SelectInfo>,
    /// 新建角色成功后置 true，选角界面需要重建槽位
    pub select_reload: bool,
    /// 新建角色被服务器拒绝时的提示
    pub character_error: Option<String>,
    /// 选中的角色
    pub selected_index: Option<i32>,
    /// 本地玩家 object_id（UserInformation 提供；mock 模式为 None=第一个 ObjectPlayer）
    pub local_player_id: Option<u32>,
    /// 服务器 UserLocation 权威位置（瓦片坐标 + 朝向），由移动系统消费
    pub self_position: Option<(i32, i32, u8)>,
    /// **最近一次**收到的服务器权威瓦片（`UserLocation`），只读留痕、不被消费。
    ///
    /// 为什么要留一份：`self_position` 是"待校正值"，会被移动系统 take 掉，且本地寻路期间
    /// 整帧跳过（不消费、等路走完再应用）。验收夹具要在**攻击前**判断"服务端是否已经跟到
    /// 客户端这一格"——客户端本地预测天然领先服务端 1 步（发包在到达那一步时才发），
    /// 而近战由服务端按「服务端玩家格 + 客户端发来的方向」结算；原点差一格就是空挥。
    /// 有了这份留痕，`state` 探针能给出 `in_sync`，夹具就能"等同步再打"而不是靠 sleep 猜。
    pub last_server_position: Option<(i32, i32)>,
}

/// 行会仓库物品存取包（M32）
/// 注意：ServerRust gate 实际解析 wire 为
/// `[change_type u8][grid u8][unique_id u64][count u32]`
/// （与 SharedRust 客户端包结构 [u8][i32][i32] 不一致），
/// 以服务端 gate 解析为准手动构造。
#[derive(Message, Debug, Clone)]
pub enum NetObject {
    Player {
        object_id: u32,
        name: String,
        /// #1374：行会名（ObjectPlayer GuildName）
        guild_name: String,
        /// #1374：行会职位名（ObjectPlayer GuildRankName）
        guild_rank_name: String,
        /// 服务端下发的名字颜色 ARGB（C# `ObjectPlayer.NameColour`；0 = 默认白）
        name_colour: i32,
        class: mir2_shared::MirClass,
        gender: mir2_shared::MirGender,
        location_x: i32,
        location_y: i32,
        direction: u8,
        hair: u8,
        weapon: i16,
        weapon_effect: i16,
        armour: i16,
        wing_effect: u8,
        /// M60 坐骑
        mount_type: i16,
        is_mounted: bool,
        /// #2892：`ObjectPlayer.Hidden`（C# `PlayerObject.cs:4799` `Hidden = Hidden`）——
        /// 进视野时就把半透明档带上，避免 `S.ObjectHidden` 先于对象创建到达而丢失
        hidden: bool,
    },
    Monster {
        object_id: u32,
        name: String,
        location_x: i32,
        location_y: i32,
        image: u16,
        direction: u8,
    },
    Npc {
        object_id: u32,
        name: String,
        image: u16,
        location_x: i32,
        location_y: i32,
        direction: u8,
    },
    /// 地面物品（ObjectItem）
    GroundItem {
        object_id: u32,
        item: InvItem,
        location_x: i32,
        location_y: i32,
    },
    /// 地面金币（#244 ObjectGold）
    GroundGold {
        object_id: u32,
        gold: u32,
        location_x: i32,
        location_y: i32,
    },
}

/// 服务器对象移除消息（ObjectRemove）
#[derive(Message, Debug, Clone, Copy)]
pub struct NetObjectRemoved(pub u32);
pub struct NetworkPlugin;

impl Plugin for NetworkPlugin {
    fn build(&self, app: &mut App) {
        let (mode, addr) = resolve_net_mode();
        app.insert_resource(NetMode(mode));
        app.insert_resource(NetServerAddr(addr));
        app.init_resource::<NetConnection>();
        app.init_resource::<SessionState>();
        app.init_resource::<AuthFeedback>();
        app.add_message::<NetObject>();
        app.add_message::<NetObjectRemoved>();
        app.add_message::<ServerEvent>();
        app.add_systems(Startup, setup_network);
        app.add_systems(Update, network_system);
    }
}

/// 网络系统面板状态参数（#65 迁移后仅剩 control 在用；其余 UI State 走 ServerEvent 总线）
#[derive(SystemParam)]
pub(crate) struct NetworkPanels<'w> {
    control: ResMut<'w, ControlState>,
}

/// 网络→游戏消息出口（对象/移动/战斗/特效；MessageWriter 替代手写 Vec 队列）
#[derive(SystemParam)]
pub(crate) struct NetworkOutbox<'w> {
    net_objects: MessageWriter<'w, NetObject>,
    net_removals: MessageWriter<'w, NetObjectRemoved>,
    motions: MessageWriter<'w, NetMotion>,
    combat: MessageWriter<'w, CombatEvent>,
    effects: MessageWriter<'w, PendingEffect>,
    /// 服务端事件（HUD/UI 等按需消费，解耦 network_system 直接改 UI State）
    server_events: MessageWriter<'w, ServerEvent>,
}

/// 网络系统：拉取服务器数据 → 解析包 → 分发处理
pub(crate) fn network_system(
    mut net: ResMut<NetConnection>,
    mut session: ResMut<SessionState>,
    mut auth: ResMut<AuthFeedback>,
    mut game_data: ResMut<GameData>,
    mut outbox: NetworkOutbox,
    mut panels: NetworkPanels,
    mut next: ResMut<NextState<AppState>>,
    time: Res<Time>,
    addr: Res<NetServerAddr>,
) {
    // M58：断线自动重连（真实 TCP / Mock 通道，指数退避）
    if net.reconnecting && net.to_server.is_none() {
        net.reconnect_timer -= time.delta_secs();
        if net.reconnect_timer <= 0.0 {
            match net.mode {
                NetworkMode::Real => match tcp::connect(&addr.0, net.client_version_hash) {
                    Ok(conn) => {
                        net.to_server = Some(conn.to_server);
                        net.tcp_events = Some(conn.from_server);
                        net.client_version_sent = false;
                        net.state = NetState::LoggingIn;
                        auth.login_error = Some("连接已恢复，正在重新登录...".to_string());
                        let creds = net.saved_login.lock().ok().map(|g| g.clone()).flatten();
                        if let Some((acct, pass)) = creds {
                            net.send_packet(&mir2_shared::packets::client::account::Login {
                                account_id: acct,
                                password: pass,
                            });
                            tracing::info!("🔌 自动重连成功，已重新发送登录请求");
                        } else {
                            net.reconnecting = false;
                            auth.login_error = Some("连接已恢复，请重新登录".to_string());
                        }
                    }
                    Err(e) => {
                        net.reconnect_attempts += 1;
                        net.reconnect_delay = (net.reconnect_delay * 2.0).min(30.0);
                        net.reconnect_timer = net.reconnect_delay;
                        auth.login_error = Some(format!(
                            "重连失败（{}），{:.0} 秒后重试（第 {} 次）",
                            e, net.reconnect_delay, net.reconnect_attempts
                        ));
                        tracing::warn!("🔌 重连失败: {}（第 {} 次）", e, net.reconnect_attempts);
                    }
                },
                NetworkMode::Mock => {
                    // #643：重建 mock 通道并重新登录
                    let (to_server, from_client) = crossbeam_channel::bounded::<Vec<u8>>(1024);
                    let (to_client, from_server) = crossbeam_channel::bounded::<Vec<u8>>(1024);
                    net.to_server = Some(to_server);
                    net.from_server = Some(from_server);
                    mock::spawn_mock(to_client, from_client);
                    net.client_version_sent = false;
                    net.state = NetState::LoggingIn;
                    auth.login_error = Some("连接已恢复，正在重新登录...".to_string());
                    let creds = net.saved_login.lock().ok().map(|g| g.clone()).flatten();
                    if let Some((acct, pass)) = creds {
                        net.send_packet(&mir2_shared::packets::client::account::Login {
                            account_id: acct,
                            password: pass,
                        });
                        tracing::info!("🔌 Mock 自动重连成功，已重新发送登录请求");
                    } else {
                        net.reconnecting = false;
                        auth.login_error = Some("连接已恢复，请重新登录".to_string());
                    }
                }
            }
        }
    }

    // 真实 TCP：TcpEvent（完整内层包 / 断线）
    if let Some(rx) = net.tcp_events.clone() {
        while let Ok(ev) = rx.try_recv() {
            match ev {
                tcp::TcpEvent::Packet(payload) => {
                    handle_packet(
                        &mut net,
                        &mut session,
                        &mut auth,
                        &mut game_data,
                        &mut outbox.net_objects,
                        &mut outbox.net_removals,
                        &mut outbox.motions,
                        &mut outbox.combat,
                        &mut outbox.effects,
                        &mut outbox.server_events,
                        &mut *panels.control,
                        &mut next,
                        &payload,
                    );
                }
                tcp::TcpEvent::Disconnected { reason } => {
                    tracing::warn!("🔌 与服务器断开: {}", reason);
                    net.state = NetState::Offline;
                    net.disconnected = Some(reason.clone());
                    auth.login_success = false;
                    net.to_server = None;
                    net.tcp_events = None;
                    // S3：断线主动切回登录场景——此前 AppState 留在 Game，重连成功后
                    // 自动 StartGame → MapChanged 只写 desired_map，OnEnter 不重跑、
                    // 世界不重建，断线前的远端玩家/地面物品成幽灵。
                    // 切回 Login 触发 OnExit(Game) 全量清理（地图块/灯光/角色/对话框），
                    // 重连入图时 Login→Game 才是真正的状态迁移，世界彻底重建。
                    // 取舍：玩家会看到登录界面一闪（好过重连后满屏幽灵实体）；
                    // 与服务端主动 Disconnect 包（handle_login.rs）同一路径。
                    // set_if_neq：登录/选角界面断线时同态 set(Login) 会真实重跑
                    // OnExit(Login)+OnEnter(Login)（Bevy 0.19 同态 set 非 no-op），
                    // 重建登录 UI、丢掉输入中的账号密码；只有 Game→Login 才需要迁移。
                    (*next).set_if_neq(AppState::Login);
                    if net.auto_reconnect {
                        net.reconnecting = true;
                        net.reconnect_delay = 2.0;
                        net.reconnect_timer = 2.0;
                        auth.login_error =
                            Some(format!("连接断开，2 秒后自动重连...（{}）", reason));
                    } else {
                        auth.login_error = Some(format!("与服务器断开连接：{}", reason));
                    }
                }
            }
        }
        return;
    }

    // Mock：外帧解码 → 内层包 → 分发
    let Some(rx) = net.from_server.clone() else {
        return;
    };
    let mut buf: Vec<u8> = Vec::new();
    let mut mock_disconnected = false;
    loop {
        let bytes = match rx.try_recv() {
            Ok(b) => b,
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                mock_disconnected = true;
                break;
            }
            Err(_) => break,
        };
        buf.extend_from_slice(&bytes);
        loop {
            match codec::decode(&buf) {
                Some(Ok((payload, consumed))) => {
                    buf.drain(..consumed);
                    handle_packet(
                        &mut net,
                        &mut session,
                        &mut auth,
                        &mut game_data,
                        &mut outbox.net_objects,
                        &mut outbox.net_removals,
                        &mut outbox.motions,
                        &mut outbox.combat,
                        &mut outbox.effects,
                        &mut outbox.server_events,
                        &mut *panels.control,
                        &mut next,
                        &payload,
                    );
                    if buf.is_empty() {
                        break;
                    }
                }
                Some(Err(e)) => {
                    tracing::warn!("⚠️ 帧解码失败: {}", e);
                    buf.clear();
                    break;
                }
                None => break,
            }
        }
    }
    // #643：Mock 通道关闭 → 与 TCP 断线同路径（disconnected + 自动重连）
    if mock_disconnected {
        tracing::warn!("🔌 Mock 服务器断开");
        net.state = NetState::Offline;
        net.disconnected = Some("mock-server-closed".to_string());
        auth.login_success = false;
        net.to_server = None;
        net.from_server = None;
        // S3：同 TCP 断线分支——切回登录场景让 OnExit(Game) 全量清理世界，
        // 重连入图时世界彻底重建，避免断线前远端对象成幽灵（详见 TCP 分支注释）；
        // set_if_neq 避免登录/选角界面断线时同态迁移重建登录 UI
        (*next).set_if_neq(AppState::Login);
        if net.auto_reconnect {
            net.reconnecting = true;
            net.reconnect_delay = 2.0;
            net.reconnect_timer = 2.0;
            auth.login_error = Some("连接断开，2 秒后自动重连...（mock）".to_string());
        } else {
            auth.login_error = Some("与服务器断开连接（mock）".to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::ecs::system::RunSystemOnce;
    use mir2_shared::packets::base::serialize_packet;
    use mir2_shared::packets::server::map::MapChanged;

    /// 挂齐 network_system 全部参数依赖的最小 App（6 条消息总线 + 资源）。
    fn net_app() -> App {
        let mut app = App::new();
        app.add_message::<NetObject>();
        app.add_message::<NetObjectRemoved>();
        app.add_message::<NetMotion>();
        app.add_message::<CombatEvent>();
        app.add_message::<PendingEffect>();
        app.add_message::<ServerEvent>();
        app.init_resource::<SessionState>();
        app.init_resource::<AuthFeedback>();
        app.init_resource::<GameData>();
        app.init_resource::<ControlState>();
        app.insert_resource(NextState::<AppState>::default());
        app.insert_resource(Time::<()>::default());
        app.insert_resource(NetServerAddr("127.0.0.1:7000".to_string()));
        app
    }

    fn map_changed_payload(file_name: &str) -> Vec<u8> {
        let mut buf = Vec::new();
        serialize_packet(
            &mut buf,
            &MapChanged {
                map_index: 1,
                file_name: file_name.to_string(),
                title: String::new(),
                minimap: 0,
                big_map: 0,
                lights: 0,
                location_x: 5,
                location_y: 6,
                direction: 0,
                map_dark_light: 0,
                music: 0,
                weather: 0,
            },
        )
        .expect("序列化 MapChanged");
        buf
    }

    /// 断线覆盖断言（TCP/Mock 两路径共用）：同帧 MapChanged 之后断线必须赢。
    fn assert_disconnect_wins(app: &App) {
        assert!(
            matches!(
                *app.world().resource::<NextState<AppState>>(),
                NextState::PendingIfNeq(AppState::Login)
            ),
            "断线必须覆盖同帧 MapChanged 的 Pending(Game)，否则卡在 Game 态满屏幽灵"
        );
        assert!(
            app.world()
                .resource::<NetConnection>()
                .disconnected
                .is_some(),
            "断线原因应已记录"
        );
        assert_eq!(
            app.world().resource::<GameData>().desired_map.as_deref(),
            Some("other_map"),
            "MapChanged 仍应正常落 desired_map（重连入图时按新图重建）"
        );
    }

    /// Pending 覆盖顺序回归（真实 TCP 路径）：同一帧内 MapChanged 包与
    /// Disconnected 事件竞争同一个 NextState 时，断线必须赢——否则
    /// PendingIfNeq(Game) 覆盖 PendingIfNeq(Login)，断线被换图掩盖、
    /// 客户端卡在 Game 态（OnExit(Game) 不触发，旧世界/远端实体全成幽灵）。
    /// network_system 按通道顺序处理事件，断线事件排在其前的包之后生效
    /// （后写覆盖先写）。红检：临时删除 TCP 断线分支的 set_if_neq(Login)，
    /// 本测试即红（NextState 停在 PendingIfNeq(Game)）。
    #[test]
    fn disconnect_overrides_same_frame_map_changed() {
        let mut app = net_app();
        let (tx, rx) = crossbeam_channel::unbounded();
        tx.send(tcp::TcpEvent::Packet(map_changed_payload("other_map")))
            .unwrap();
        tx.send(tcp::TcpEvent::Disconnected {
            reason: "test-drop".to_string(),
        })
        .unwrap();
        let conn = NetConnection {
            mode: NetworkMode::Real,
            state: NetState::InGame,
            tcp_events: Some(rx),
            ..Default::default()
        };
        app.insert_resource(conn);

        app.world_mut()
            .run_system_once(network_system)
            .expect("驱动 network_system");

        assert_disconnect_wins(&app);
    }

    /// Pending 覆盖顺序回归（Mock 路径）：与 TCP 同语义——mock 通道里
    /// MapChanged 帧送达后通道关闭，mock_disconnected 分支在包循环之后执行，
    /// 断线同样必须覆盖同帧换图。红检：临时删除 mock 断线分支的
    /// set_if_neq(Login)，本测试即红。
    #[test]
    fn mock_disconnect_overrides_same_frame_map_changed() {
        let mut app = net_app();
        let (tx, rx) = crossbeam_channel::bounded::<Vec<u8>>(16);
        let mut frame = Vec::new();
        codec::encode(&map_changed_payload("other_map"), &mut frame);
        tx.send(frame).unwrap();
        drop(tx); // 关闭通道 → 包消费完后 mock_disconnected
        let conn = NetConnection {
            mode: NetworkMode::Mock,
            state: NetState::InGame,
            from_server: Some(rx),
            ..Default::default()
        };
        app.insert_resource(conn);

        app.world_mut()
            .run_system_once(network_system)
            .expect("驱动 network_system");

        assert_disconnect_wins(&app);
    }
}
