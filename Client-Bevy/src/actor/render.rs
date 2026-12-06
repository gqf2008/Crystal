// ============================================================================
// actor 模块拆分（#72）
// ============================================================================

use super::components::*;
use crate::actor::{LocalPlayer, MonsterName, NpcName, PlayerName};
use crate::map_renderer::{make_image, GameData, GameLibraries};
use crate::resources::libraries::{ArrayLibType, LibraryName};
use crate::scenes::AppState;
use crate::ui::sprite_ui::{UiFont, UiImageCache};
use bevy::prelude::*;
use bevy::sprite::Anchor;

pub(crate) fn actor_sprite_render(
    mut libs: ResMut<GameLibraries>,
    mut images: ResMut<Assets<Image>>,
    mut cache: ResMut<ActorImageCache>,
    mut q: Query<(&mut Sprite, &mut Transform, &SpriteLayer)>,
) {
    for (mut sprite, mut transform, layer) in &mut q {
        let idx = layer.frame.max(0) as u32;
        let key = (layer.lib as u8, layer.slot, idx);

        let cached = match cache.map.get(&key) {
            Some(c) => Some(CachedSprite {
                handle: c.handle.clone(),
                width: c.width,
                height: c.height,
                offset_x: c.offset_x,
                offset_y: c.offset_y,
            }),
            None => match libs
                .0
                .get_array_image(layer.lib, layer.slot as usize, idx as usize)
            {
                Some(info) => {
                    if let Some(rgba) = info.rgba.clone() {
                        let handle = images.add(make_image(
                            rgba,
                            info.width.max(0) as u32,
                            info.height.max(0) as u32,
                        ));
                        let c = CachedSprite {
                            handle,
                            width: info.width.max(0) as u32,
                            height: info.height.max(0) as u32,
                            offset_x: info.offset_x as i32,
                            offset_y: info.offset_y as i32,
                        };
                        cache.map.insert(key, c);
                        Some(CachedSprite {
                            handle: cache.map[&key].handle.clone(),
                            width: cache.map[&key].width,
                            height: cache.map[&key].height,
                            offset_x: cache.map[&key].offset_x,
                            offset_y: cache.map[&key].offset_y,
                        })
                    } else {
                        None
                    }
                }
                None => None,
            },
        };

        match cached {
            Some(c) => {
                sprite.image = c.handle;
                sprite.color = Color::srgba(1.0, 1.0, 1.0, layer.alpha);
                // 相对父实体（演员脚点）的本地坐标：macroquad 里图左上角在
                // (pos.x + offset_x, pos.y + offset_y)，Bevy 以中心为锚且 y 向上
                transform.translation = Vec3::new(
                    c.offset_x as f32 + c.width as f32 / 2.0,
                    -(c.offset_y as f32 + c.height as f32 / 2.0),
                    0.0,
                );
            }
            None => {
                // #28：帧号无效 → 默认图会渲染成白块；记日志便于排查
                if std::env::var_os("ACTOR_DEBUG").is_some() {
                    tracing::warn!(
                        "[ACTOR] 无效帧 lib={} slot={} idx={}",
                        layer.lib,
                        layer.slot,
                        idx
                    );
                }
                sprite.image = Handle::default();
            }
        }
    }
}

/// 头顶名字标签（#152 C# 玩家/NPC/怪物名字显示）
#[derive(Component)]
pub struct ActorNameLabel;

/// 已生成名字标签的父实体标记
#[derive(Component)]
pub struct ActorNamed;

/// #1402：行会名子标签标记（更新/移除用）
#[derive(Component)]
pub struct ActorGuildLabel;

/// 为新增角色生成头顶名字（世界空间 Text2d，跟随角色移动）
pub fn actor_name_label_system(
    mut commands: Commands,
    actors: Query<
        (
            Entity,
            Option<&PlayerName>,
            Option<&MonsterName>,
            Option<&NpcName>,
            Option<&PlayerGuildName>,
        ),
        (
            Without<ActorNamed>,
            Without<LocalPlayer>,
            Without<ActorNameLabel>,
        ),
    >,
    mut fonts: ResMut<Assets<Font>>,
    mut ui_font: ResMut<UiFont>,
) {
    if !ui_font.0.is_strong() {
        crate::ui::sprite_ui::ensure_ui_font(&mut fonts, &mut ui_font);
    }
    let font = ui_font.0.clone();
    for (e, p, m, n, g) in &actors {
        let (text, color) = if let Some(n) = n {
            (n.0.clone(), Color::srgb(0.4, 1.0, 0.4))
        } else if let Some(m) = m {
            (m.0.clone(), Color::srgb(1.0, 0.3, 0.3))
        } else if let Some(p) = p {
            (p.0.clone(), Color::WHITE)
        } else {
            continue;
        };
        crate::game::movement::safe_insert(&mut commands, e, ActorNamed);
        let guild = g.filter(|g| !g.0.is_empty()).map(|g| g.0.clone());
        let mut spawned: Vec<Entity> = Vec::new();
        commands.entity(e).with_children(|p| {
            // #1374：行会名标签（名字上方，小字青色，C# 风格）
            if let Some(guild) = &guild {
                spawned.push(
                    p.spawn((
                        ActorGuildLabel,
                        ActorNameLabel,
                        Text2d::new(guild.clone()),
                        bevy::sprite::Anchor::TOP_CENTER,
                        TextFont {
                            font: FontSource::Handle(font.clone()),
                            font_size: FontSize::Px(9.0),
                            ..default()
                        },
                        TextColor(Color::srgb(0.3, 0.9, 1.0)),
                        Transform::from_xyz(0.0, 42.0, 0.0),
                    ))
                    .id(),
                );
            }
            spawned.push(
                p.spawn((
                    ActorNameLabel,
                    Text2d::new(text.clone()),
                    bevy::sprite::Anchor::TOP_CENTER,
                    TextFont {
                        font: FontSource::Handle(font.clone()),
                        font_size: FontSize::Px(11.0),
                        ..default()
                    },
                    TextColor(color),
                    Transform::from_xyz(0.0, 28.0, 0.0),
                ))
                .id(),
            );
        });
        // C# PlayerObject.cs:5335/5362 NameLabel/GuildLabel OutLine=true OutLineColour=Black：
        // 头顶名字与行会名带黑色描边（行会 9px、名字 11px）
        if guild.is_some() {
            if let Some(guild_label) = spawned.first() {
                crate::ui::outlined_text::outline_on(
                    &mut commands,
                    *guild_label,
                    guild.as_deref().unwrap_or(""),
                    font.clone(),
                    9.0,
                    bevy::sprite::Anchor::TOP_CENTER,
                    true,
                );
            }
        }
        if let Some(name_label) = spawned.last() {
            crate::ui::outlined_text::outline_on(
                &mut commands,
                *name_label,
                &text,
                font.clone(),
                11.0,
                bevy::sprite::Anchor::TOP_CENTER,
                true,
            );
        }
    }
}

/// #1402：行会名标签即时更新——按 PlayerGuildName 创建/更新/移除已存在玩家的 ActorGuildLabel
pub fn actor_guild_label_system(
    mut commands: Commands,
    players: Query<(Entity, Option<&PlayerGuildName>), (With<ActorNamed>, Without<LocalPlayer>)>,
    guild_labels: Query<(Entity, &ChildOf), With<ActorGuildLabel>>,
    mut texts: Query<&mut Text2d, With<ActorGuildLabel>>,
    mut shadows: Query<
        (&ChildOf, &mut Text2d),
        (
            With<crate::ui::outlined_text::OutlineShadow>,
            Without<ActorGuildLabel>,
        ),
    >,
    mut fonts: ResMut<Assets<Font>>,
    mut ui_font: ResMut<UiFont>,
) {
    if !ui_font.0.is_strong() {
        crate::ui::sprite_ui::ensure_ui_font(&mut fonts, &mut ui_font);
    }
    let font = ui_font.0.clone();
    for (e, guild) in &players {
        let desired = guild.map(|g| g.0.clone()).filter(|s| !s.is_empty());
        let existing = guild_labels
            .iter()
            .find(|(_, ch)| ch.parent() == e)
            .map(|(le, _)| le);
        match (desired, existing) {
            (Some(name), Some(le)) => {
                if let Ok(mut t) = texts.get_mut(le) {
                    if t.0 != name {
                        t.0 = name.clone();
                    }
                }
                // 描边副本直接同步兜底：本系统已以 .before(sync_outline_system) 排序
                // （actor/mod.rs），但仍不依赖 sync 的变更检测捕捉改名写入
                for (child, mut st) in &mut shadows {
                    if child.parent() == le && st.0 != name {
                        st.0 = name.clone();
                    }
                }
            }
            (Some(name), None) => {
                let mut spawned: Vec<Entity> = Vec::new();
                commands.entity(e).with_children(|p| {
                    spawned.push(
                        p.spawn((
                            ActorGuildLabel,
                            ActorNameLabel,
                            Text2d::new(name.clone()),
                            bevy::sprite::Anchor::TOP_CENTER,
                            TextFont {
                                font: FontSource::Handle(font.clone()),
                                font_size: FontSize::Px(9.0),
                                ..default()
                            },
                            TextColor(Color::srgb(0.3, 0.9, 1.0)),
                            Transform::from_xyz(0.0, 42.0, 0.0),
                        ))
                        .id(),
                    );
                });
                // C# PlayerObject.cs:5362 GuildLabel OutLine=true：行会名黑色描边
                if let Some(label) = spawned.first() {
                    crate::ui::outlined_text::outline_on(
                        &mut commands,
                        *label,
                        &name,
                        font.clone(),
                        9.0,
                        bevy::sprite::Anchor::TOP_CENTER,
                        true,
                    );
                }
            }
            (None, Some(le)) => {
                crate::game::movement::safe_despawn(&mut commands, le);
            }
            (None, None) => {}
        }
    }
}

/// PK 名字染色（#178 C# ObjectColourChanged；`color == None` = 默认色）。
///
/// 同时保留服务端原始 ARGB：`Color` 是线性 f32，往返换算会丢字节，
/// 不能当自动化断言面（control `nearby` 直接用 `argb`）。
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct ActorNameColour {
    /// 服务端下发的 ARGB（C# `Color.ToArgb`；0 = 默认白）
    pub argb: i32,
    /// 渲染用颜色；`None` = 默认白
    pub color: Option<Color>,
}

impl ActorNameColour {
    /// 由服务端 ARGB 构造（0 = 默认白）。
    pub fn from_argb(argb: i32) -> Self {
        let color = if argb != 0 {
            let rgba = argb as u32;
            Some(Color::srgb(
                ((rgba >> 16) & 0xFF) as f32 / 255.0,
                ((rgba >> 8) & 0xFF) as f32 / 255.0,
                (rgba & 0xFF) as f32 / 255.0,
            ))
        } else {
            None
        };
        Self { argb, color }
    }
}

/// 按 ActorNameColour 更新头顶名字颜色
pub fn actor_name_colour_system(
    actors: Query<(Entity, &ActorNameColour)>,
    mut labels: Query<(&ChildOf, &mut TextColor, &ActorNameLabel)>,
) {
    for (e, colour) in &actors {
        let Some(c) = colour.color else { continue };
        for (child, mut tc, _) in &mut labels {
            if child.parent() == e && tc.0 != c {
                tc.0 = c;
            }
        }
    }
}

/// 消费 S.ObjectColourChanged：给对应角色挂 ActorNameColour
pub fn object_colour_server_events(
    mut commands: Commands,
    mut events: MessageReader<crate::network::server_event::ServerEvent>,
    actors: Query<(Entity, &NetObjectId)>,
) {
    use crate::network::server_event::ServerEvent;
    for ev in events.read() {
        if let ServerEvent::ObjectColourChanged {
            object_id,
            name_colour_argb,
        } = ev
        {
            for (e, id) in &actors {
                if id.0 == *object_id {
                    crate::game::movement::safe_insert(
                        &mut commands,
                        e,
                        ActorNameColour::from_argb(*name_colour_argb),
                    );
                    break;
                }
            }
        }
    }
}

/// #236 中毒染层：根实体挂 PoisonTint 时，把子图层 Sprite 染绿（actor_sprite_render 之后运行）
pub(crate) fn apply_poison_tint(
    roots: Query<(Entity, Has<super::components::PoisonTint>, &Children)>,
    mut sprites: Query<&mut Sprite>,
) {
    for (_root, poisoned, children) in &roots {
        for c in children.iter() {
            if let Ok(mut sp) = sprites.get_mut(c) {
                let alpha = sp.color.alpha();
                sp.color = if poisoned {
                    Color::srgba(0.45, 1.0, 0.45, alpha)
                } else {
                    Color::srgba(1.0, 1.0, 1.0, alpha)
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::ecs::system::RunSystemOnce;
    use bevy::ecs::world::CommandQueue;

    /// 行会名改名 → 描边副本立即同步（.before(sync_outline_system) 排序之外的
    /// 兜底直写；回归：移除 (Some, Some) 分支的副本同步循环则本测试变红）
    #[test]
    fn guild_label_rename_syncs_outline_shadows() {
        use crate::ui::outlined_text::{outline_on, OutlineShadow};

        let mut world = World::new();
        // UiFont 强句柄 → 系统跳过 ensure_ui_font 的读盘路径（空字体仅作句柄占位）
        let mut fonts = Assets::<Font>::default();
        let font = fonts.add(Font::from_bytes(vec![]));
        world.insert_resource(fonts);
        world.insert_resource(UiFont(font.clone()));

        let mut queue = CommandQueue::default();
        let mut commands = Commands::new(&mut queue, &world);
        let player = commands
            .spawn((ActorNamed, PlayerGuildName("旧行会".to_string())))
            .id();
        commands.entity(player).with_children(|p| {
            p.spawn((
                ActorGuildLabel,
                ActorNameLabel,
                Text2d::new("旧行会"),
                bevy::sprite::Anchor::TOP_CENTER,
                TextFont {
                    font: FontSource::Handle(font.clone()),
                    font_size: FontSize::Px(9.0),
                    ..default()
                },
                TextColor(Color::srgb(0.3, 0.9, 1.0)),
                Transform::from_xyz(0.0, 42.0, 0.0),
            ));
        });
        queue.apply(&mut world);
        let label = world
            .query_filtered::<Entity, With<ActorGuildLabel>>()
            .single(&world)
            .unwrap();
        // 挂 4 个描边副本（与生产路径一致的 outline_on）
        let mut commands = Commands::new(&mut queue, &world);
        outline_on(
            &mut commands,
            label,
            "旧行会",
            font.clone(),
            9.0,
            bevy::sprite::Anchor::TOP_CENTER,
            true,
        );
        queue.apply(&mut world);

        // 无变化：系统运行不误写
        world
            .run_system_once(actor_guild_label_system)
            .expect("系统应成功");

        // 改名 → 标签与 4 个描边副本同步
        world.get_mut::<PlayerGuildName>(player).unwrap().0 = "新行会".to_string();
        world
            .run_system_once(actor_guild_label_system)
            .expect("系统应成功");
        assert_eq!(world.get::<Text2d>(label).unwrap().0, "新行会");
        for e in world
            .query_filtered::<Entity, With<OutlineShadow>>()
            .iter(&world)
        {
            assert_eq!(world.get::<Text2d>(e).unwrap().0, "新行会", "副本同步");
        }
    }

    #[test]
    fn actor_name_colour_keeps_server_argb() {
        let red = ActorNameColour::from_argb(0xFFFF_0000u32 as i32);
        assert_eq!(red.argb, 0xFFFF_0000u32 as i32);
        assert_eq!(red.color, Some(Color::srgb(1.0, 0.0, 0.0)));

        let brown = ActorNameColour::from_argb(0xFFA5_2A2Au32 as i32);
        assert_eq!(brown.argb, 0xFFA5_2A2Au32 as i32);

        // 0 = 服务端明确下发的白色，与「从未收到颜色」在渲染上同义但 ARGB 可区分
        let white = ActorNameColour::from_argb(0);
        assert_eq!(white.argb, 0);
        assert_eq!(white.color, None);
    }
}
