use innodb::api::{
    ColAttr, ColType, Config, DbErr, Engine, LckMode, Result, ShutdownMode,
    TableSchema, TblFmt, TrxLevel,
};

#[tokio::main]
async fn main() -> Result<()> {
    std::fs::create_dir_all("db").unwrap();
    let mut config = Config::new();
    config.set_text("data_home_dir", "./db/")?;
    config.set_text("log_group_home_dir", "./db/")?;
    let engine = Engine::startup(config, Some("Barracuda")).await?;

    // A table with a number as its key, and a text.
    engine.database_create("test").await?;
    let mut table = TableSchema::new("test/t1", TblFmt::Compact, 0)?;
    table.add_col("id", ColType::Int, ColAttr::UNSIGNED, 0, 4)?;
    table.add_col("name", ColType::Varchar, ColAttr::NONE, 0, 32)?;
    let mut key = table.add_index("PRIMARY")?;
    key.add_col("id", 0)?;
    key.set_clustered();

    let trx = engine.trx_begin(TrxLevel::Serializable).await?;
    trx.schema_lock_exclusive().await?;
    trx.table_create(&table).await?;
    trx.commit().await?;

    // Insert two rows.
    let trx = engine.trx_begin(TrxLevel::RepeatableRead).await?;
    let mut cursor = engine.open_table("test/t1", Some(&trx)).await?;
    cursor.lock(LckMode::Ix).await?;
    for (id, name) in [(1, "Ada"), (2, "Mira")] {
        let mut row = cursor.clust_read_tuple_create();
        row.write_u32(0, id)?;
        row.col_set_value(1, Some(name.as_bytes()))?;
        cursor.insert_row(&row).await?;
    }

    // Read them back in the order of the key.
    let mut row = cursor.clust_read_tuple_create();
    let mut at = cursor.first().await;
    while at.is_ok() {
        cursor.read_row(&mut row).await?;
        println!("{:?} {:?}", row.read_u32(0)?, row.col_get_value(1)?);
        at = cursor.next().await;
    }
    assert_eq!(at.unwrap_err(), DbErr::EndOfIndex);
    cursor.close().await?;
    trx.commit().await?;

    engine.shutdown(ShutdownMode::Normal).await
}
