// ============================================================================
// actor 模块拆分（#72）
// ============================================================================

use super::components::*;
use super::frames::actor_frame;
use super::spawn_helpers::*;
use crate::game::movement::MoveTween;
use crate::map_renderer::{GameData, GameLibraries, TILE_HEIGHT, TILE_WIDTH};
use crate::network::{NetObject, NetObjectRemoved};
use crate::resources::libraries::{ArrayLibType, LibraryName};
use crate::ui::sprite_ui::{UiFont, UiImageCache};
use bevy::prelude::*;
use bevy::sprite::Anchor;
use mir2_shared::{MirAction, MirClass, MirGender};

pub(crate) fn spawn_net_objects_when_ready(
    mut commands: Commands,
    data: Res<GameData>,
    mut spawns: MessageReader<NetObject>,
    session: Res<crate::network::SessionState>,
    mut libs: ResMut<GameLibraries>,
    mut images: ResMut<Assets<Image>>,
    mut cache: ResMut<UiImageCache>,
    mut fonts: ResMut<Assets<Font>>,
    mut ui_font: ResMut<UiFont>,
    sound_bank: Res<crate::game::sound::SoundBank>,
    mut audio_assets: ResMut<Assets<bevy::audio::AudioSource>>,
    mut actors: Query<(Entity, &NetObjectId, Option<&MountState>)>,
    children: Query<&Children>,
    mut layers: Query<&mut SpriteLayer>,
    // 下马时连坐骑 ghost 残影层一起移除（ghost 无 SpriteLayer，单独查询）
    ghost_layers: Query<&GhostLayer>,
) {
    if data.map.is_none() {
        return;
    }
    let pending: Vec<NetObject> = spawns.read().cloned().collect();
    if pending.is_empty() {
        return;
    }
    // mock 模式没有 UserInformation → local_player_id=None，第一个 ObjectPlayer 视为本地
    let mut local_spawned = session.local_player_id.is_some();
    for obj in &pending {
        let is_local = match obj {
            NetObject::Player { object_id, .. } => {
                if session.local_player_id == Some(*object_id) {
                    true
                } else if session.local_player_id.is_none() && !local_spawned {
                    local_spawned = true;
                    true
                } else {
                    false
                }
            }
            _ => false,
        };
        match obj {
            NetObject::GroundGold {
                object_id,
                gold,
                location_x,
                location_y,
            } => spawn_ground_gold(
                &mut commands,
                &mut libs,
                &mut images,
                &mut cache,
                &mut fonts,
                &mut ui_font,
                *gold,
                *location_x,
                *location_y,
                *object_id,
            ),
            NetObject::GroundItem {
                object_id,
                item,
                location_x,
                location_y,
            } => spawn_ground_item(
                &mut commands,
                &mut libs,
                &mut images,
                &mut cache,
                &mut fonts,
                &mut ui_font,
                item,
                *location_x,
                *location_y,
                *object_id,
            ),
            NetObject::Player {
                object_id,
                mount_type,
                is_mounted,
                guild_name,
                class,
                gender,
                hair,
                weapon,
                weapon_effect,
                armour,
                wing_effect,
                hidden,
                name_colour,
                ..
            } => {
                // M60：已存在的玩家（骑乘/下马重发 ObjectPlayer）→ 只更新坐骑层，不重复生成
                // #1402：加退会/职位变化重发 ObjectPlayer → 即时更新行会名标签（#1374 续）
                let existing = actors
                    .iter()
                    .find(|(_, id, _)| id.0 == *object_id)
                    .map(|(e, _, _)| e);
                if let Some(ent) = existing {
                    let has_mount = actors.iter().any(|(e, _, m)| e == ent && m.is_some());
                    if *is_mounted && *mount_type >= 0 && !has_mount {
                        commands.entity(ent).insert(MountState {
                            mount_type: *mount_type,
                        });
                        // 与初始生成同源：attach_mount_layer 含坐骑 ghost 残影层
                        // （骑乘穿过遮挡物时残影不再只剩身体）
                        crate::actor::attach_mount_layer(&mut commands, ent, *mount_type);
                        tracing::info!("🐴 玩家 {} 骑乘坐骑 type={}", object_id, mount_type);
                    } else if !*is_mounted && has_mount {
                        commands.entity(ent).remove::<MountState>();
                        // 坐骑层 + 坐骑 ghost 残影层一并移除（helper 与生成同源）
                        crate::actor::detach_mount_layers(
                            &mut commands,
                            &children,
                            &layers,
                            &ghost_layers,
                            ent,
                        );
                        tracing::info!("🐴 玩家 {} 下马", object_id);
                    }
                    // C# `PlayerObject.cs:241`：重发 ObjectPlayer 也带当前名字颜色
                    // （灰/红名随视野重发刷新；旧实现只消费 ObjectColourChanged，出生色丢失）
                    commands
                        .entity(ent)
                        .insert(crate::actor::ActorNameColour::from_argb(*name_colour));
                    // #1402：重发 ObjectPlayer 时同步行会名标签
                    if guild_name.is_empty() {
                        commands.entity(ent).remove::<PlayerGuildName>();
                    } else {
                        commands
                            .entity(ent)
                            .insert(PlayerGuildName(guild_name.clone()));
                    }
                    // #1606：重发 ObjectPlayer（换装/发型）→ 即时更新 ActorAppearance（装备外观）
                    commands.entity(ent).insert(ActorAppearance {
                        class: *class,
                        gender: *gender,
                        armour: *armour as u16,
                        hair: *hair,
                        weapon: *weapon,
                        weapon_effect: *weapon_effect,
                        wing_effect: *wing_effect,
                    });
                    // #2892：重发 ObjectPlayer（C# `RefreshHidden` 路径）也要刷新半透明档
                    commands
                        .entity(ent)
                        .insert(crate::game::object_state::HiddenObject { hidden: *hidden });
                    continue;
                }
                spawn_net_object_entity(
                    &mut commands,
                    obj,
                    is_local,
                    &sound_bank,
                    &mut audio_assets,
                    None,
                );
            }
            _ => {
                // #1813：Monster/Npc 同 id 已存在 → 传给生成函数做去重更新
                let existing = match obj {
                    NetObject::Monster { object_id, .. } | NetObject::Npc { object_id, .. } => {
                        actors
                            .iter()
                            .find(|(_, id, _)| id.0 == *object_id)
                            .map(|(e, _, _)| e)
                    }
                    _ => None,
                };
                spawn_net_object_entity(
                    &mut commands,
                    obj,
                    is_local,
                    &sound_bank,
                    &mut audio_assets,
                    existing,
                );
            }
        }
    }
    tracing::info!("🌐 网络对象生成完成: {} 个", pending.len());
}

/// 按网络对象生成实体；is_local_player 时生成受控本地玩家（无 DemoBehavior）
fn spawn_net_object_entity(
    commands: &mut Commands,
    obj: &NetObject,
    is_local_player: bool,
    sound_bank: &crate::game::sound::SoundBank,
    audio_assets: &mut Assets<bevy::audio::AudioSource>,
    existing: Option<Entity>,
) {
    // 瓦片坐标 → 世界像素（脚点）
    let wx = |tx: i32| tx as f32 * TILE_WIDTH + TILE_WIDTH / 2.0;
    let wy = |ty: i32| ty as f32 * TILE_HEIGHT + TILE_HEIGHT;

    match obj {
        NetObject::Player {
            object_id,
            name,
            guild_name,
            guild_rank_name: _,
            class,
            gender,
            location_x,
            location_y,
            direction: _,
            hair,
            weapon,
            weapon_effect,
            armour,
            wing_effect,
            mount_type,
            is_mounted,
            hidden,
            name_colour,
        } => {
            tracing::debug!(
                "🧍 NetObject::Player id={} name={} loc=({},{}) local={}",
                object_id,
                name,
                location_x,
                location_y,
                is_local_player
            );
            // 注意：世界坐标 y 向下取负（与地图/怪物/NPC 一致），此前玩家未取负导致镜像位置
            let e = if is_local_player {
                tracing::debug!(
                    "🧍 生成本地玩家 world=({:.0},{:.0})",
                    wx(*location_x),
                    -wy(*location_y)
                );
                spawn_local_player_with(
                    commands,
                    wx(*location_x),
                    -wy(*location_y),
                    *class,
                    *gender,
                    *armour,
                    *hair,
                    *weapon,
                    *weapon_effect,
                    *wing_effect,
                    *object_id,
                    *mount_type,
                    *is_mounted,
                )
            } else {
                spawn_remote_player_with(
                    commands,
                    wx(*location_x),
                    -wy(*location_y),
                    *class,
                    *gender,
                    *armour,
                    *hair,
                    *weapon,
                    *weapon_effect,
                    *wing_effect,
                    *object_id,
                    *mount_type,
                    *is_mounted,
                )
            };
            commands.entity(e).insert(PlayerName(name.clone()));
            // C# `PlayerObject.cs:241`：出生包就带名字颜色（白=0 也落地，
            // 让探针能区分「服务端说白」与「还没收到过颜色」）
            commands
                .entity(e)
                .insert(crate::actor::ActorNameColour::from_argb(*name_colour));
            // #1374：行会名标签（非空才插）
            if !guild_name.is_empty() {
                commands
                    .entity(e)
                    .insert(PlayerGuildName(guild_name.clone()));
            }
            // #2892：`Hidden`（半透明档）随进视野包落地；`Changed` 由
            // `object_state::apply_hidden_alpha` 消费（与生成顺序无关）
            commands
                .entity(e)
                .insert(crate::game::object_state::HiddenObject { hidden: *hidden });
        }
        NetObject::GroundGold { .. } => {}
        NetObject::Monster {
            object_id,
            name,
            location_x,
            location_y,
            image,
            direction,
        } => {
            // #1813：同 id 已存在（地图重进/重生/时序重发）→ 更新位置/名字/方向，不重复生成
            // （否则幽灵实体停在旧位置，ObjectWalk 更新 A、攻击读 B → 近战瞄错格空挥）
            if let Some(ent) = existing {
                let (nx, ny) = (wx(*location_x), wy(*location_y));
                commands
                    .entity(ent)
                    .insert(Transform::from_xyz(nx, -ny, depth_z(-ny)))
                    .insert(MonsterName(name.clone()))
                    .insert(ActorAnim {
                        action: MirAction::Standing,
                        direction: *direction,
                        frame_index: 0,
                        elapsed_ms: 0.0,
                    })
                    .remove::<MoveTween>();
                return;
            }
            let e = spawn_monster(
                commands,
                *image,
                wx(*location_x),
                wy(*location_y),
                *direction,
            );
            commands
                .entity(e)
                .insert((NetObjectId(*object_id), MonsterName(name.clone())));
            // #1631：怪物出现音（C# SetAction(Standing) → PlayAppearSound，MonsterObject.cs:284-296）
            if let Some(sound_id) = crate::game::sound::monster_appear_sound(*image as u16, false) {
                crate::game::sound::play_sound(commands, audio_assets, sound_bank, sound_id);
            }
        }
        NetObject::Npc {
            object_id,
            name,
            image,
            location_x,
            location_y,
            direction,
        } => {
            // #1813：同 id 已存在 → 更新位置/名字/方向，不重复生成（同 Monster 去重）
            if let Some(ent) = existing {
                let (nx, ny) = (wx(*location_x), wy(*location_y));
                commands
                    .entity(ent)
                    .insert(Transform::from_xyz(nx, -ny, depth_z(-ny)))
                    .insert(NpcName(name.clone()))
                    .insert(ActorAnim {
                        action: MirAction::Standing,
                        direction: *direction,
                        frame_index: 0,
                        elapsed_ms: 0.0,
                    })
                    .remove::<MoveTween>();
                return;
            }
            let e = spawn_npc(
                commands,
                *image,
                wx(*location_x),
                wy(*location_y),
                *direction,
            );
            commands
                .entity(e)
                .insert((NetObjectId(*object_id), NpcName(name.clone())));
        }
        // 地面物品在 spawn_net_objects_when_ready 中带资源生成，此处不处理
        NetObject::GroundItem { .. } => {}
    }
}

/// 生成地面物品实体：Items 库图标 + 名称标签（原版 C# ItemObject 地面渲染）
fn spawn_ground_item(
    commands: &mut Commands,
    libs: &mut GameLibraries,
    images: &mut Assets<Image>,
    cache: &mut UiImageCache,
    fonts: &mut Assets<Font>,
    ui_font: &mut UiFont,
    item: &crate::game::dialogs::inventory::InvItem,
    tx: i32,
    ty: i32,
    object_id: u32,
) {
    libs.0.ensure_initialized();
    if !ui_font.0.is_strong() {
        crate::ui::sprite_ui::ensure_ui_font(fonts, ui_font);
    }
    let font = ui_font.0.clone();
    let wx = tx as f32 * TILE_WIDTH + TILE_WIDTH / 2.0;
    let wy = ty as f32 * TILE_HEIGHT + TILE_HEIGHT;
    let z = depth_z(wy);
    let e = commands
        .spawn((
            GroundItem {
                name: item.name.clone(),
            },
            NetObjectId(object_id),
            Transform::from_xyz(wx, -wy + 8.0, z),
            Visibility::default(),
        ))
        .id();
    let icon =
        crate::ui::sprite_ui::ui_image(libs, images, cache, ground_item_lib(), item.image as usize);
    // 实机判据（按日志取值，不靠像素猜）：地面物品取 DNItems，不是背包用的 Items 库
    tracing::info!(
        "📦 地面物品 id={} '{}' → {}[{}]",
        object_id,
        item.name,
        ground_item_lib().default_path(),
        item.image
    );
    if let Some(h) = icon {
        commands.entity(e).with_children(|p| {
            // 物品图标：原版 `ItemObject.Load(S.ObjectItem)` 是
            // `BodyLibrary = Libraries.FloorItems; DrawFrame = info.Image;`
            // （`Client/MirObjects/ItemObject.cs:32-36`，`Libraries.FloorItems` = `Data/DNItems`，
            // `Client/MirGraphics/MLibrary.cs:85`）。`Items`(5380 帧) 与 `DNItems`(5280 帧) 是
            // 同一套物品索引的两个不同美术库：前者是背包/商店图标，后者是地面掉落图。
            p.spawn((
                Sprite::from_image(h),
                Anchor::CENTER,
                Transform::from_xyz(0.0, 0.0, 0.1),
            ));
            // 名称标签（白字，图标上方）
            p.spawn((
                Text2d::new(item.name.clone()),
                Anchor::TOP_LEFT,
                TextFont {
                    font: FontSource::Handle(font),
                    font_size: FontSize::Px(10.0),
                    ..default()
                },
                // #1737：地面物品名字按品质着色（C# ItemObject NameColour by Grade：
                // Rare DeepSkyBlue / Legendary DarkOrange / Mythical Plum / Heroic Red）
                TextColor(match item.grade {
                    5 => Color::srgb(0.0, 0.749, 1.0),     // Rare DeepSkyBlue
                    6 => Color::srgb(1.0, 0.549, 0.0),     // Legendary DarkOrange
                    7 => Color::srgb(0.867, 0.627, 0.867), // Mythical Plum
                    8 => Color::srgb(1.0, 0.0, 0.0),       // Heroic Red
                    _ => Color::WHITE,
                }),
                Transform::from_xyz(-22.0, -22.0, 0.2),
            ));
        });
    }
}

/// 地面物品/金币用的美术库（原版 `Libraries.FloorItems` = `Data/DNItems`）。
///
/// 单一出口：地面渲染的库选择只在这里，门禁钉住它（改回 `Items` 即红）。
pub(crate) fn ground_item_lib() -> LibraryName {
    LibraryName::FloorItems
}

/// 金币掉落图在 `DNItems` 里的帧号——照抄原版 `ItemObject.Load(S.ObjectGold)`
/// （`Client/MirObjects/ItemObject.cs:52-60`）：<100 → 112、<200 → 113、<500 → 114、
/// <1000 → 115、否则 116。此前本端统一画一个 14×14 的金色彩块（#244 落地的占位）。
pub(crate) fn gold_frame(gold: u32) -> usize {
    if gold < 100 {
        112
    } else if gold < 200 {
        113
    } else if gold < 500 {
        114
    } else if gold < 1000 {
        115
    } else {
        116
    }
}

/// 金币掉落名的文案——原版 `ClientTextKeys.GoldAmount`，中文串
/// `Client/Localization/Chinese.json:295` = `"金币 ({0:###,###,###})"`；
/// `{0:###,###,###}` 是 `ToString("###,###,###")` 风格的三位分节（与 HUD 金币同格式）。
pub(crate) fn gold_label_text(gold: u32) -> String {
    format!("金币 ({})", crate::game::hud::format_gold(gold))
}

/// #244 生成地面金币实体：`DNItems` 金币堆帧 + "{N} 金币"标签
/// （原版 `ItemObject.Load(S.ObjectGold)` + `ItemObject.Draw`）
fn spawn_ground_gold(
    commands: &mut Commands,
    libs: &mut GameLibraries,
    images: &mut Assets<Image>,
    cache: &mut UiImageCache,
    fonts: &mut Assets<Font>,
    ui_font: &mut UiFont,
    gold: u32,
    tx: i32,
    ty: i32,
    object_id: u32,
) {
    if !ui_font.0.is_strong() {
        crate::ui::sprite_ui::ensure_ui_font(fonts, ui_font);
    }
    libs.0.ensure_initialized();
    let font = ui_font.0.clone();
    let wx = tx as f32 * TILE_WIDTH + TILE_WIDTH / 2.0;
    let wy = ty as f32 * TILE_HEIGHT + TILE_HEIGHT;
    let z = depth_z(wy);
    let icon =
        crate::ui::sprite_ui::ui_image(libs, images, cache, ground_item_lib(), gold_frame(gold));
    // 实机判据（按日志取值，不靠像素猜）：地面金币必须取 DNItems 的金币堆帧
    tracing::info!(
        "💰 地面金币 id={} gold={} → {}[{}]",
        object_id,
        gold,
        ground_item_lib().default_path(),
        gold_frame(gold)
    );
    let e = commands
        .spawn((
            GroundGold { gold },
            NetObjectId(object_id),
            Transform::from_xyz(wx, -wy + 8.0, z),
            Visibility::default(),
        ))
        .id();
    commands.entity(e).with_children(|p| {
        // 金币堆图标（DNItems[112..=116]；取不到图才退回旧的金色彩块）
        match icon.clone() {
            Some(h) => {
                p.spawn((
                    Sprite::from_image(h),
                    Anchor::CENTER,
                    Transform::from_xyz(0.0, 0.0, 0.1),
                ));
            }
            None => {
                p.spawn((
                    Sprite {
                        image: images.add(crate::map_renderer::make_image(
                            vec![255, 255, 255, 255],
                            1,
                            1,
                        )),
                        color: Color::srgb(1.0, 0.85, 0.2),
                        custom_size: Some(Vec2::splat(14.0)),
                        ..default()
                    },
                    Anchor::CENTER,
                    Transform::from_xyz(0.0, 0.0, 0.1),
                ));
            }
        }
        // 金币标签：原版 `ItemObject.Load(S.ObjectGold)` 的
        // `Name = ClientTextMap.GetLocalization(ClientTextKeys.GoldAmount, info.Gold)`，
        // 中文串在 `Client/Localization/Chinese.json:295` = `"金币 ({0:###,###,###})"`
        // → 前缀「金币 」+ 三位分节千分位（此前本端写成 "{N} 金币"，格式与顺序都不对）。
        p.spawn((
            Text2d::new(gold_label_text(gold)),
            Anchor::TOP_LEFT,
            TextFont {
                font: FontSource::Handle(font),
                font_size: FontSize::Px(10.0),
                ..default()
            },
            TextColor(Color::srgb(1.0, 0.9, 0.3)),
            Transform::from_xyz(-22.0, -22.0, 0.2),
        ));
    });
}

/// 处理 ObjectRemove：按 NetObjectId 删除对应实体
pub(crate) fn despawn_removed_objects(
    mut commands: Commands,
    mut removals: MessageReader<NetObjectRemoved>,
    query: Query<(Entity, &NetObjectId)>,
) {
    let to_remove: Vec<u32> = removals.read().map(|r| r.0).collect();
    if to_remove.is_empty() {
        return;
    }
    for (e, id) in &query {
        if to_remove.contains(&id.0) {
            tracing::debug!("🗑️ 移除对象实体 id={}", id.0);
            commands.entity(e).despawn();
        }
    }
}

/// 演示角色生成一次标记。
/// 评审 MINOR：用 Resource 而非 `Local<bool>`——OnExit(Game) 清掉演示玩家后重进 Game
/// 须重新生成（Local 无法跨状态复位，见 ActorPlugin OnExit 重置）。
#[derive(Resource, Default)]
pub(crate) struct DemoActorsSpawned(pub bool);

/// 等待地图加载完成后生成演示角色（每个 Game 会话只跑一次）
pub(crate) fn spawn_demo_actors_when_ready(
    mut commands: Commands,
    data: Res<GameData>,
    mut done: ResMut<DemoActorsSpawned>,
) {
    // 演示角色只在 --demo 模式下生成（默认走网络 mock 对象）
    if !std::env::args().any(|a| a == "--demo") {
        return;
    }
    if done.0 {
        return;
    }
    let Some(map) = data.map.as_ref() else {
        return;
    };
    done.0 = true;

    let cx = (map.width as f32 * TILE_WIDTH) / 2.0;
    let cy = (map.height as f32 * TILE_HEIGHT) / 2.0;

    spawn_player(&mut commands, cx, cy - 4.0 * TILE_HEIGHT);
    spawn_monster(
        &mut commands,
        1,
        cx - 4.0 * TILE_WIDTH,
        cy + 2.0 * TILE_HEIGHT,
        0,
    );
    spawn_monster(
        &mut commands,
        5,
        cx + 4.0 * TILE_WIDTH,
        cy - 3.0 * TILE_HEIGHT,
        0,
    );
    spawn_monster(
        &mut commands,
        9,
        cx - 3.0 * TILE_WIDTH,
        cy + 4.0 * TILE_HEIGHT,
        0,
    );
    spawn_npc(
        &mut commands,
        0,
        cx + 3.0 * TILE_WIDTH,
        cy + 3.0 * TILE_HEIGHT,
        0,
    );
}

/// 实现角色与建筑/树的经典交错遮挡）
pub fn depth_z(world_y: f32) -> f32 {
    crate::map_renderer::depth_y(world_y)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 门禁：地面物品/金币必须取原版 `Libraries.FloorItems`（`Data/DNItems`），
    /// 不是背包/商店图标库 `Items`。
    ///
    /// 原版依据：`Client/MirObjects/ItemObject.cs:32`（`S.ObjectItem`）与 `:49`（`S.ObjectGold`）
    /// 都写 `BodyLibrary = Libraries.FloorItems`，而 `Client/MirGraphics/MLibrary.cs:85`
    /// 把 `FloorItems` 绑定到 `Data/DNItems`。
    ///
    /// 阳性对照（落地时实做）：把 `ground_item_lib()` 改回 `LibraryName::Items` → 本测试立即红。
    #[test]
    fn ground_item_library_is_floor_items_dnitems() {
        assert_eq!(
            ground_item_lib(),
            LibraryName::FloorItems,
            "地面物品库必须是 DNItems（原版 ItemObject 用 Libraries.FloorItems）"
        );
        assert_ne!(
            ground_item_lib(),
            LibraryName::Items,
            "Items 是背包/商店图标库；地面掉落图在 DNItems（两者索引同空间、美术不同）"
        );
        // 路径也钉住：DNItems 是原版 FloorItems 的实际数据文件
        assert_eq!(ground_item_lib().default_path(), "DNItems");
    }

    /// 门禁：金币堆帧号逐档照抄原版 `ItemObject.Load(S.ObjectGold)`
    /// （`Client/MirObjects/ItemObject.cs:52-60`）。
    ///
    /// 阳性对照（落地时实做）：把 `gold_frame` 的 `<200` 档改回 112 → 本测试红。
    #[test]
    fn gold_frame_matches_csharp_amount_tiers() {
        assert_eq!(gold_frame(0), 112);
        assert_eq!(gold_frame(99), 112);
        assert_eq!(gold_frame(100), 113);
        assert_eq!(gold_frame(199), 113);
        assert_eq!(gold_frame(200), 114);
        assert_eq!(gold_frame(499), 114);
        assert_eq!(gold_frame(500), 115);
        assert_eq!(gold_frame(999), 115);
        assert_eq!(gold_frame(1000), 116);
        assert_eq!(gold_frame(u32::MAX), 116);
    }

    /// 门禁：金币掉落名文案对齐原版中文本地化串
    /// `Client/Localization/Chinese.json:295` = `"金币 ({0:###,###,###})"`。
    ///
    /// 阳性对照（落地时实做）：把 `gold_label_text` 改回旧写法
    /// `format!("{} 金币", gold)` → 本测试立即红（顺序与千分位都不符）。
    #[test]
    fn gold_label_matches_csharp_chinese_localization() {
        assert_eq!(gold_label_text(1), "金币 (1)");
        assert_eq!(gold_label_text(999), "金币 (999)");
        assert_eq!(gold_label_text(1000), "金币 (1,000)");
        assert_eq!(gold_label_text(1234567), "金币 (1,234,567)");
        assert_ne!(gold_label_text(1000), "1000 金币");
    }
}
