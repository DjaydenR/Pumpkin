use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use pumpkin_data::damage::DamageType;
use pumpkin_data::effect::StatusEffect;
use pumpkin_data::entity::EntityType;
use pumpkin_data::potion::Effect;

use crate::entity::projectile::ProjectileHit;
use crate::{
    entity::{Entity, EntityBase, EntityBaseFuture, NBTStorage, projectile::ThrownItemEntity},
    server::Server,
};

const WITHER_SKULL_DAMAGE: f32 = 8.0;
const WITHER_SKULL_EXPLOSION_POWER: f32 = 1.0;

pub struct WitherSkullEntity {
    pub thrown: ThrownItemEntity,
}

impl WitherSkullEntity {
    pub async fn new(entity: Entity) -> Self {
        let thrown = ThrownItemEntity {
            entity,
            owner_id: None,
            collides_with_projectiles: false,
            has_hit: AtomicBool::new(false),
        };

        Self { thrown }
    }

    pub async fn new_shot(
        entity: Entity,
        shooter: &Entity,
        direction: pumpkin_util::math::vector3::Vector3<f64>,
    ) -> Self {
        let thrown = ThrownItemEntity::new(entity, shooter);
        thrown
            .entity
            .set_velocity(direction.multiply(0.95, 0.95, 0.95))
            .await;
        Self { thrown }
    }
}

impl NBTStorage for WitherSkullEntity {}

impl EntityBase for WitherSkullEntity {
    fn tick<'a>(
        &'a self,
        caller: Arc<dyn EntityBase>,
        server: &'a Server,
    ) -> EntityBaseFuture<'a, ()> {
        Box::pin(async move {
            // Neutralize default projectile gravity for wither skull flight.
            let mut velocity = self.thrown.entity.velocity.load();
            velocity.y += 0.03;
            self.thrown.entity.velocity.store(velocity);

            self.thrown.process_tick(caller, server).await;
        })
    }

    fn get_entity(&self) -> &Entity {
        self.thrown.get_entity()
    }

    fn get_living_entity(&self) -> Option<&crate::entity::living::LivingEntity> {
        None
    }

    fn as_nbt_storage(&self) -> &dyn NBTStorage {
        self
    }

    fn on_hit(&self, hit: ProjectileHit) -> EntityBaseFuture<'_, ()> {
        Box::pin(async move {
            let impact_pos = hit.hit_pos();

            if let ProjectileHit::Entity {
                ref entity,
                hit_pos,
                ..
            } = hit
            {
                if entity.get_entity().entity_type != &EntityType::WITHER {
                    entity
                        .damage_with_context(
                            entity.as_ref(),
                            WITHER_SKULL_DAMAGE,
                            DamageType::WITHER_SKULL,
                            Some(hit_pos),
                            None,
                            None,
                        )
                        .await;

                    if let Some(living_entity) = entity.get_living_entity() {
                        let effect = Effect {
                            effect_type: &StatusEffect::WITHER,
                            duration: 200,
                            amplifier: 1,
                            ambient: false,
                            show_particles: true,
                            show_icon: true,
                            blend: true,
                        };

                        if let Some(player) = entity.get_player() {
                            player.send_effect(effect.clone()).await;
                        }
                        living_entity.add_effect(effect).await;
                    }
                }
            }

            self.get_entity()
                .world
                .load()
                .explode(impact_pos, WITHER_SKULL_EXPLOSION_POWER)
                .await;
        })
    }
}
