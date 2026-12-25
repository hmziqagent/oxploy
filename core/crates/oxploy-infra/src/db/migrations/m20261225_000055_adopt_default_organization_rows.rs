use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, sea_query::Expr};
use sea_orm_migration::prelude::*;

use crate::db::entities::{ai, certificate, notification, organization, registry, server, ssh_key};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        let Some(first) = organization::Entity::find()
            .order_by_asc(organization::Column::CreatedAt)
            .one(db)
            .await?
        else {
            return Ok(());
        };

        macro_rules! adopt {
            ($entity:ident) => {
                $entity::Entity::update_many()
                    .col_expr($entity::Column::OrganizationId, Expr::value(first.id.clone()))
                    .filter($entity::Column::OrganizationId.eq("default"))
                    .exec(db)
                    .await?;
            };
        }
        adopt!(ssh_key);
        adopt!(certificate);
        adopt!(registry);
        adopt!(ai);
        adopt!(server);
        adopt!(notification);
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Ok(())
    }
}
