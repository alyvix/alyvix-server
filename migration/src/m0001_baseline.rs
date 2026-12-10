// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Baseline schema.
//!
//! Same tables and constraints of the legacy `alyvix_service` database, except that the
//! per-session `testcases.flow_<session_id>` columns are replaced by the `session_testcases`
//! association table. The `performances_<testcase_id>` tables are created at runtime, when the
//! first measures of a test case arrive.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const ORDER_ID_SEQUENCE: &str = "testcases_order_id_seq";

#[derive(DeriveIden)]
enum Tenants {
    Table,
    Id,
    Name,
    Description,
}

#[derive(DeriveIden)]
enum Timeperiods {
    Table,
    Id,
    DisplayName,
    ObjectName,
    Ranges,
    Hash,
    TenantId,
}

#[derive(DeriveIden)]
enum Settings {
    Table,
    Id,
    PrivateKey,
    SuccessfulRetentionPeriod,
    FailedRetentionPeriod,
    LogRetentionPeriod,
    AllAnnotationImages,
    AlyvixServiceVersion,
    DisableApiBelowV3,
}

#[derive(DeriveIden)]
enum Sessions {
    Table,
    Id,
    Domain,
    Username,
    Password,
    Width,
    Height,
    Control,
    ScalingFactor,
    TestcaseWaitingPeriod,
    SessionWaitingPeriod,
    Port,
    Status,
    StatusDetails,
    TenantId,
}

#[derive(DeriveIden)]
enum Testcases {
    Table,
    Id,
    OrderId,
    Name,
    Filename,
    Arguments,
    Compression,
    TimeperiodId,
    TenantId,
}

#[derive(DeriveIden)]
enum SessionTestcases {
    Table,
    SessionId,
    TestcaseId,
}

#[derive(DeriveIden)]
enum Log {
    Table,
    Id,
    #[sea_orm(iden = "log_level")]
    Level,
    Date,
    Message,
    Domain,
    Username,
    LineNumber,
    LineText,
    FunctionName,
    ClassName,
    ExceptionType,
    Filename,
}

#[derive(DeriveIden)]
enum NatsInflux {
    Table,
    Id,
    TenantId,
    NatsIpPort,
    NatsSubjectName,
    NatsInfluxdbVersion,
}

#[derive(DeriveIden)]
enum Tags {
    Table,
    Id,
    Name,
    Description,
    TenantId,
}

#[derive(DeriveIden)]
enum TagsTestcases {
    Table,
    Id,
    TagId,
    TestcaseId,
}

#[derive(DeriveIden)]
enum OpenTelemetry {
    Table,
    Id,
    TenantId,
    ServiceName,
    DeploymentEnvironment,
    Endpoint,
    AuthorizationHeader,
    TenantSecret,
}

fn id<T: IntoIden>(column: T) -> ColumnDef {
    ColumnDef::new(column)
        .integer()
        .not_null()
        .auto_increment()
        .primary_key()
        .to_owned()
}

fn tenant_fk<T: IntoIden + 'static>(table: T, column: T) -> ForeignKeyCreateStatement {
    ForeignKey::create()
        .from(table, column)
        .to(Tenants::Table, Tenants::Id)
        .to_owned()
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(Tenants::Table)
                    .col(id(Tenants::Id))
                    .col(ColumnDef::new(Tenants::Name).string().not_null())
                    .col(ColumnDef::new(Tenants::Description).string())
                    .index(
                        Index::create()
                            .name("tenant_name")
                            .col(Tenants::Name)
                            .unique(),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(Timeperiods::Table)
                    .col(id(Timeperiods::Id))
                    .col(ColumnDef::new(Timeperiods::DisplayName).string().not_null())
                    .col(ColumnDef::new(Timeperiods::ObjectName).string().not_null())
                    .col(ColumnDef::new(Timeperiods::Ranges).json_binary().not_null())
                    .col(ColumnDef::new(Timeperiods::Hash).string().not_null())
                    .col(ColumnDef::new(Timeperiods::TenantId).integer())
                    .foreign_key(&mut tenant_fk(Timeperiods::Table, Timeperiods::TenantId))
                    .index(
                        Index::create()
                            .name("object_name_tenant_id_key")
                            .col(Timeperiods::ObjectName)
                            .col(Timeperiods::TenantId)
                            .unique(),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(Settings::Table)
                    .col(id(Settings::Id))
                    .col(
                        ColumnDef::new(Settings::PrivateKey)
                            .string()
                            .not_null()
                            .unique_key(),
                    )
                    .col(
                        ColumnDef::new(Settings::SuccessfulRetentionPeriod)
                            .integer()
                            .not_null()
                            .default(24),
                    )
                    .col(
                        ColumnDef::new(Settings::FailedRetentionPeriod)
                            .integer()
                            .not_null()
                            .default(72),
                    )
                    .col(
                        ColumnDef::new(Settings::LogRetentionPeriod)
                            .integer()
                            .not_null()
                            .default(72),
                    )
                    .col(
                        ColumnDef::new(Settings::AllAnnotationImages)
                            .boolean()
                            .not_null()
                            .default(true),
                    )
                    .col(
                        ColumnDef::new(Settings::AlyvixServiceVersion)
                            .string()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(Settings::DisableApiBelowV3)
                            .boolean()
                            .not_null()
                            .default(true),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(Sessions::Table)
                    .col(id(Sessions::Id))
                    .col(ColumnDef::new(Sessions::Domain).string().not_null())
                    .col(ColumnDef::new(Sessions::Username).string().not_null())
                    .col(ColumnDef::new(Sessions::Password).string().not_null())
                    .col(ColumnDef::new(Sessions::Width).integer().not_null())
                    .col(ColumnDef::new(Sessions::Height).integer().not_null())
                    .col(ColumnDef::new(Sessions::Control).string().default("stop"))
                    .col(ColumnDef::new(Sessions::ScalingFactor).integer().not_null())
                    .col(
                        ColumnDef::new(Sessions::TestcaseWaitingPeriod)
                            .integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(Sessions::SessionWaitingPeriod)
                            .integer()
                            .not_null()
                            .default(0),
                    )
                    .col(ColumnDef::new(Sessions::Port).integer())
                    .col(ColumnDef::new(Sessions::Status).string_len(30))
                    .col(ColumnDef::new(Sessions::StatusDetails).json_binary())
                    .col(ColumnDef::new(Sessions::TenantId).integer())
                    .foreign_key(&mut tenant_fk(Sessions::Table, Sessions::TenantId))
                    .index(
                        Index::create()
                            .name("sessions_domain_username_key")
                            .col(Sessions::Domain)
                            .col(Sessions::Username)
                            .unique(),
                    )
                    .to_owned(),
            )
            .await?;

        let db = manager.get_connection();
        db.execute_unprepared(&format!("CREATE SEQUENCE {ORDER_ID_SEQUENCE}"))
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(Testcases::Table)
                    .col(id(Testcases::Id))
                    .col(
                        ColumnDef::new(Testcases::OrderId)
                            .integer()
                            .not_null()
                            .default(Expr::cust(format!("nextval('{ORDER_ID_SEQUENCE}')"))),
                    )
                    .col(ColumnDef::new(Testcases::Name).string().not_null())
                    .col(ColumnDef::new(Testcases::Filename).string().not_null())
                    .col(ColumnDef::new(Testcases::Arguments).string())
                    .col(
                        ColumnDef::new(Testcases::Compression)
                            .string()
                            .default("lossless"),
                    )
                    .col(ColumnDef::new(Testcases::TimeperiodId).integer())
                    .col(ColumnDef::new(Testcases::TenantId).integer())
                    .foreign_key(
                        ForeignKey::create()
                            .from(Testcases::Table, Testcases::TimeperiodId)
                            .to(Timeperiods::Table, Timeperiods::Id),
                    )
                    .foreign_key(&mut tenant_fk(Testcases::Table, Testcases::TenantId))
                    .index(
                        Index::create()
                            .name("testcase_name_tenant_id")
                            .col(Testcases::Name)
                            .col(Testcases::TenantId)
                            .unique(),
                    )
                    .to_owned(),
            )
            .await?;
        db.execute_unprepared(&format!(
            "ALTER SEQUENCE {ORDER_ID_SEQUENCE} OWNED BY testcases.order_id"
        ))
        .await?;

        manager
            .create_table(
                Table::create()
                    .table(SessionTestcases::Table)
                    .col(
                        ColumnDef::new(SessionTestcases::SessionId)
                            .integer()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(SessionTestcases::TestcaseId)
                            .integer()
                            .not_null(),
                    )
                    .primary_key(
                        Index::create()
                            .col(SessionTestcases::SessionId)
                            .col(SessionTestcases::TestcaseId),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .from(SessionTestcases::Table, SessionTestcases::SessionId)
                            .to(Sessions::Table, Sessions::Id)
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .from(SessionTestcases::Table, SessionTestcases::TestcaseId)
                            .to(Testcases::Table, Testcases::Id)
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("ix_session_testcases_testcase_id")
                    .table(SessionTestcases::Table)
                    .col(SessionTestcases::TestcaseId)
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(Log::Table)
                    .col(id(Log::Id))
                    .col(ColumnDef::new(Log::Level).string().not_null())
                    .col(
                        ColumnDef::new(Log::Date)
                            .timestamp_with_time_zone()
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .col(ColumnDef::new(Log::Message).string().not_null())
                    .col(ColumnDef::new(Log::Domain).string())
                    .col(ColumnDef::new(Log::Username).string())
                    .col(ColumnDef::new(Log::LineNumber).integer())
                    .col(ColumnDef::new(Log::LineText).string())
                    .col(ColumnDef::new(Log::FunctionName).string())
                    .col(ColumnDef::new(Log::ClassName).string())
                    .col(ColumnDef::new(Log::ExceptionType).string())
                    .col(ColumnDef::new(Log::Filename).string())
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("ix_log_date")
                    .table(Log::Table)
                    .col(Log::Date)
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(NatsInflux::Table)
                    .col(id(NatsInflux::Id))
                    .col(ColumnDef::new(NatsInflux::TenantId).integer().not_null())
                    .col(ColumnDef::new(NatsInflux::NatsIpPort).string().not_null())
                    .col(
                        ColumnDef::new(NatsInflux::NatsSubjectName)
                            .string()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(NatsInflux::NatsInfluxdbVersion)
                            .integer()
                            .not_null(),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(Tags::Table)
                    .col(id(Tags::Id))
                    .col(ColumnDef::new(Tags::Name).string().not_null())
                    .col(ColumnDef::new(Tags::Description).string())
                    .col(ColumnDef::new(Tags::TenantId).integer().not_null())
                    .foreign_key(&mut tenant_fk(Tags::Table, Tags::TenantId))
                    .index(
                        Index::create()
                            .name("tag_name_tenant_id")
                            .col(Tags::Name)
                            .col(Tags::TenantId)
                            .unique(),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(TagsTestcases::Table)
                    .col(id(TagsTestcases::Id))
                    .col(ColumnDef::new(TagsTestcases::TagId).integer().not_null())
                    .col(
                        ColumnDef::new(TagsTestcases::TestcaseId)
                            .integer()
                            .not_null(),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .from(TagsTestcases::Table, TagsTestcases::TagId)
                            .to(Tags::Table, Tags::Id),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .from(TagsTestcases::Table, TagsTestcases::TestcaseId)
                            .to(Testcases::Table, Testcases::Id),
                    )
                    .index(
                        Index::create()
                            .name("tag_id_testcase_id")
                            .col(TagsTestcases::TagId)
                            .col(TagsTestcases::TestcaseId)
                            .unique(),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(OpenTelemetry::Table)
                    .col(id(OpenTelemetry::Id))
                    .col(ColumnDef::new(OpenTelemetry::TenantId).integer().not_null())
                    .col(
                        ColumnDef::new(OpenTelemetry::ServiceName)
                            .string()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(OpenTelemetry::DeploymentEnvironment)
                            .string()
                            .not_null(),
                    )
                    .col(ColumnDef::new(OpenTelemetry::Endpoint).string().not_null())
                    .col(
                        ColumnDef::new(OpenTelemetry::AuthorizationHeader)
                            .string()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(OpenTelemetry::TenantSecret)
                            .string()
                            .not_null(),
                    )
                    .to_owned(),
            )
            .await?;

        // The service version is aligned at every startup.
        manager
            .exec_stmt(
                Query::insert()
                    .into_table(Settings::Table)
                    .columns([Settings::PrivateKey, Settings::AlyvixServiceVersion])
                    .values_panic(["".into(), "".into()])
                    .to_owned(),
            )
            .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in [
            OpenTelemetry::Table.into_iden(),
            TagsTestcases::Table.into_iden(),
            Tags::Table.into_iden(),
            NatsInflux::Table.into_iden(),
            Log::Table.into_iden(),
            SessionTestcases::Table.into_iden(),
            Testcases::Table.into_iden(),
            Sessions::Table.into_iden(),
            Settings::Table.into_iden(),
            Timeperiods::Table.into_iden(),
            Tenants::Table.into_iden(),
        ] {
            manager
                .drop_table(Table::drop().table(table).to_owned())
                .await?;
        }
        manager
            .get_connection()
            .execute_unprepared(&format!("DROP SEQUENCE IF EXISTS {ORDER_ID_SEQUENCE}"))
            .await?;
        Ok(())
    }
}
