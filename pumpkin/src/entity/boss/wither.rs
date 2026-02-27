use std::collections::HashSet;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, AtomicI32, Ordering::Relaxed},
};

use pumpkin_data::entity::EntityType;
use pumpkin_data::item::Item;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::item::ItemStack;
use rand::RngExt;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::entity::{
    Entity, EntityBase, EntityBaseFuture, NBTStorage,
    ai::goal::{
        active_target::ActiveTargetGoal, look_around::LookAroundGoal,
        look_at_entity::LookAtEntityGoal, revenge::RevengeGoal,
    },
    mob::{Mob, MobEntity},
    projectile::wither_skull::WitherSkullEntity,
};
use crate::world::bossbar::{Bossbar, BossbarColor, BossbarDivisions, BossbarFlags};

const BOSSBAR_VIEW_DISTANCE: f64 = 96.0;
const MAIN_HEAD_COOLDOWN: i32 = 20;
const SIDE_HEAD_COOLDOWN: i32 = 40;
const SIDE_HEAD_COOLDOWN_VARIANCE: i32 = 20;
const SIDE_HEAD_SHOOT_CHANCE: i32 = 4;
const FLIGHT_SPEED: f64 = 0.45;
const FLIGHT_VERTICAL_SPEED: f64 = 0.3;
const FLIGHT_STANDOFF_DISTANCE: f64 = 8.0;
const FLIGHT_ACCELERATION: f64 = 0.2;
const FLIGHT_IDLE_DAMPING: f64 = 0.92;
const FLIGHT_TAKEOFF_BOOST: f64 = 0.28;

pub struct WitherEntity {
    pub mob_entity: MobEntity,
    head_cooldowns: [AtomicI32; 3],
    bossbar_uuid: Uuid,
    bossbar_players: Mutex<HashSet<Uuid>>,
    dropped_nether_star: AtomicBool,
}

impl WitherEntity {
    pub async fn new(entity: Entity) -> Arc<Self> {
        let bossbar_uuid = entity.entity_uuid;
        let mut mob_entity = MobEntity::new(entity);
        mob_entity.attack_damage = 10.0;
        mob_entity.follow_range = 40.0;

        let wither = Self {
            mob_entity,
            head_cooldowns: std::array::from_fn(|_| AtomicI32::new(0)),
            bossbar_uuid,
            bossbar_players: Mutex::new(HashSet::new()),
            dropped_nether_star: AtomicBool::new(false),
        };
        let mob_arc = Arc::new(wither);
        let mob_weak: Weak<dyn Mob> = {
            let mob_arc: Arc<dyn Mob> = mob_arc.clone();
            Arc::downgrade(&mob_arc)
        };

        mob_arc.mob_entity.living_entity.movement_speed.store(0.3);

        {
            let mut goal_selector = mob_arc.mob_entity.goals_selector.lock().await;
            let mut target_selector = mob_arc.mob_entity.target_selector.lock().await;

            goal_selector.add_goal(
                8,
                LookAtEntityGoal::with_default(mob_weak, &EntityType::PLAYER, 8.0),
            );
            goal_selector.add_goal(8, Box::new(LookAroundGoal::default()));

            target_selector.add_goal(
                1,
                ActiveTargetGoal::with_default(&mob_arc.mob_entity, &EntityType::PLAYER, true),
            );
            target_selector.add_goal(2, Box::new(RevengeGoal::new(true)));
        };

        mob_arc
    }

    fn create_bossbar(&self) -> Bossbar {
        let entity = &self.mob_entity.living_entity.entity;
        let max_health = entity.entity_type.max_health.unwrap_or(300.0).max(1.0);
        let health = (self.mob_entity.living_entity.health.load() / max_health).clamp(0.0, 1.0);

        Bossbar {
            uuid: self.bossbar_uuid,
            title: self.get_name(),
            health,
            color: BossbarColor::Purple,
            division: BossbarDivisions::Notches20,
            flags: BossbarFlags::NoFlags,
        }
    }

    async fn clear_bossbar(&self) {
        let world = self.mob_entity.living_entity.entity.world.load();
        let tracked_players: Vec<Uuid> = {
            let mut tracked = self.bossbar_players.lock().await;
            let tracked_players = tracked.iter().copied().collect();
            tracked.clear();
            tracked_players
        };

        for player_uuid in tracked_players {
            if let Some(player) = world.get_player_by_uuid(player_uuid) {
                player.remove_bossbar(self.bossbar_uuid).await;
            }
        }
    }

    async fn sync_bossbar(&self) {
        let entity = &self.mob_entity.living_entity.entity;
        let world = entity.world.load();
        let nearby_players = world.get_nearby_players(entity.pos.load(), BOSSBAR_VIEW_DISTANCE);
        let nearby_player_uuids: HashSet<Uuid> = nearby_players
            .iter()
            .map(|player| player.gameprofile.id)
            .collect();

        let (removed_player_uuids, players_to_add, players_to_update) = {
            let mut tracked = self.bossbar_players.lock().await;

            let removed_player_uuids: Vec<Uuid> = tracked
                .iter()
                .filter(|uuid| !nearby_player_uuids.contains(uuid))
                .copied()
                .collect();
            for uuid in &removed_player_uuids {
                tracked.remove(uuid);
            }

            let mut players_to_add = Vec::new();
            let mut players_to_update = Vec::new();
            for player in &nearby_players {
                if tracked.insert(player.gameprofile.id) {
                    players_to_add.push(player.clone());
                } else {
                    players_to_update.push(player.clone());
                }
            }

            (removed_player_uuids, players_to_add, players_to_update)
        };

        for player_uuid in removed_player_uuids {
            if let Some(player) = world.get_player_by_uuid(player_uuid) {
                player.remove_bossbar(self.bossbar_uuid).await;
            }
        }

        let bossbar = self.create_bossbar();
        for player in players_to_add {
            player.send_bossbar(&bossbar).await;
        }
        for player in players_to_update {
            player
                .update_bossbar_health(&self.bossbar_uuid, bossbar.health)
                .await;
        }
    }

    fn get_head_position(&self, head: usize) -> Vector3<f64> {
        let entity = &self.mob_entity.living_entity.entity;
        let pos = entity.pos.load();
        let yaw = f64::from(entity.yaw.load().to_radians());

        let forward = Vector3::new(-yaw.sin(), 0.0, yaw.cos());
        let right = Vector3::new(forward.z, 0.0, -forward.x);
        let main_head = Vector3::new(pos.x, pos.y + entity.get_eye_height() - 0.3, pos.z);

        match head {
            1 => main_head + right * 0.9 + Vector3::new(0.0, 0.3, 0.0),
            2 => main_head - right * 0.9 + Vector3::new(0.0, 0.3, 0.0),
            _ => main_head,
        }
    }

    async fn shoot_head_at_target(&self, head: usize, target: &dyn EntityBase) {
        let wither_entity = &self.mob_entity.living_entity.entity;
        let source = self.get_head_position(head);

        let target_entity = target.get_entity();
        let target_pos = target_entity.pos.load();
        let target_eye = Vector3::new(
            target_pos.x,
            target_pos.y + target_entity.get_eye_height() * 0.7,
            target_pos.z,
        );

        let direction_to_target = target_eye - source;
        if direction_to_target.length_squared() <= 1.0e-6 {
            return;
        }
        let direction = direction_to_target.normalize();
        let spawn_pos = source + direction * 0.6;

        let world = wither_entity.world.load();
        let skull_entity = Entity::new(world.clone(), spawn_pos, &EntityType::WITHER_SKULL);
        let skull = WitherSkullEntity::new_shot(skull_entity, wither_entity, direction).await;
        world.spawn_entity(Arc::new(skull)).await;
    }

    fn tick_head_cooldowns(&self) {
        for cooldown in &self.head_cooldowns {
            let value = cooldown.load(Relaxed);
            if value > 0 {
                cooldown.store(value - 1, Relaxed);
            }
        }
    }

    fn set_head_cooldown(&self, head: usize) {
        if head == 0 {
            self.head_cooldowns[head].store(MAIN_HEAD_COOLDOWN, Relaxed);
            return;
        }

        let mut rng = rand::rng();
        let cooldown = SIDE_HEAD_COOLDOWN + rng.random_range(0..SIDE_HEAD_COOLDOWN_VARIANCE.max(1));
        self.head_cooldowns[head].store(cooldown, Relaxed);
    }

    fn can_head_shoot(&self, head: usize) -> bool {
        self.head_cooldowns[head].load(Relaxed) <= 0
    }

    fn update_flight_motion(&self, target: Option<&dyn EntityBase>) {
        let entity = &self.mob_entity.living_entity.entity;
        let pos = entity.pos.load();
        let mut velocity = entity.velocity.load();

        if let Some(target) = target {
            let target_entity = target.get_entity();
            let target_pos = target_entity.pos.load();
            let target_eye = Vector3::new(
                target_pos.x,
                target_pos.y + target_entity.get_eye_height() * 0.8,
                target_pos.z,
            );

            let to_target = target_eye - pos;
            if to_target.length_squared() > 1.0e-6 {
                let direction = to_target.normalize();
                let distance = to_target.length();

                let distance_factor = if distance < FLIGHT_STANDOFF_DISTANCE {
                    -0.25
                } else {
                    1.0
                };

                let desired_velocity = Vector3::new(
                    direction.x * FLIGHT_SPEED * distance_factor,
                    direction.y.clamp(-0.8, 0.8) * FLIGHT_VERTICAL_SPEED,
                    direction.z * FLIGHT_SPEED * distance_factor,
                );

                velocity = velocity.multiply(
                    1.0 - FLIGHT_ACCELERATION,
                    1.0 - FLIGHT_ACCELERATION,
                    1.0 - FLIGHT_ACCELERATION,
                ) + desired_velocity * FLIGHT_ACCELERATION;
            }
        } else {
            velocity = velocity.multiply(
                FLIGHT_IDLE_DAMPING,
                FLIGHT_IDLE_DAMPING,
                FLIGHT_IDLE_DAMPING,
            );
        }

        if entity.on_ground.load(std::sync::atomic::Ordering::SeqCst) {
            velocity.y = velocity.y.max(FLIGHT_TAKEOFF_BOOST);
        }

        velocity.x = velocity.x.clamp(-0.6, 0.6);
        velocity.y = velocity.y.clamp(-0.45, 0.45);
        velocity.z = velocity.z.clamp(-0.6, 0.6);

        entity.velocity.store(velocity);
        entity
            .velocity_dirty
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl NBTStorage for WitherEntity {}

impl Mob for WitherEntity {
    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn mob_tick<'a>(&'a self, _caller: &'a Arc<dyn EntityBase>) -> EntityBaseFuture<'a, ()> {
        Box::pin(async move {
            let entity = &self.mob_entity.living_entity.entity;
            let living = &self.mob_entity.living_entity;

            if living.dead.load(Relaxed) || living.health.load() <= 0.0 {
                if !self.dropped_nether_star.swap(true, Relaxed) {
                    let world = entity.world.load();
                    world
                        .drop_stack(
                            &entity.block_pos.load(),
                            ItemStack::new(1, &Item::NETHER_STAR),
                        )
                        .await;
                }
                self.clear_bossbar().await;
                return;
            }
            if !entity.is_alive() {
                self.clear_bossbar().await;
                return;
            }

            self.sync_bossbar().await;
            self.tick_head_cooldowns();
            self.mob_entity.navigator.lock().await.stop();

            let target = self.mob_entity.target.lock().await.clone();
            let Some(target) = target else {
                self.update_flight_motion(None);
                return;
            };
            if !target.get_entity().is_alive() {
                self.update_flight_motion(None);
                return;
            }

            if let Some(player) = target.get_player()
                && (player.is_creative() || player.is_spectator())
            {
                self.set_mob_target(None).await;
                self.update_flight_motion(None);
                return;
            }

            self.update_flight_motion(Some(target.as_ref()));

            for head in 0..3 {
                if !self.can_head_shoot(head) {
                    continue;
                }

                if head != 0 {
                    let mut rng = rand::rng();
                    if rng.random_range(0..SIDE_HEAD_SHOOT_CHANCE.max(1)) != 0 {
                        continue;
                    }
                }

                self.shoot_head_at_target(head, target.as_ref()).await;
                self.set_head_cooldown(head);
            }
        })
    }

    fn get_mob_gravity(&self) -> f64 {
        0.0
    }
}
