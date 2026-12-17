use crate::debug;
use hiqlite::macros::params;
use hiqlite::{Client, Error, Row};
use jiff::{
    Timestamp,
    civil::{Date, DateTime, Time},
};

#[derive(Debug, Clone, PartialEq)]
struct Data {
    id: i64,
    id_none: Option<i64>,
    id_opt: Option<i64>,
    name: String,
    name_none: Option<String>,
    name_opt: Option<String>,
    is_bool: bool,
    utc: Timestamp,
    naive_date: Date,
    naive_time: Time,
    naive_dt: DateTime,
    json: serde_json::Value,
}

impl From<&mut Row<'_>> for Data {
    fn from(row: &mut Row) -> Self {
        Self {
            id: row.get("id"),
            id_none: row.get("id_none"),
            id_opt: row.get("id_opt"),
            name: row.get("name"),
            name_none: row.get("name_none"),
            name_opt: row.get("name_opt"),
            is_bool: row.get("is_bool"),
            utc: row.get("utc"),
            naive_date: row.get("naive_date"),
            naive_time: row.get("naive_time"),
            naive_dt: row.get("naive_dt"),
            json: row.get("json"),
        }
    }
}

/// The datetime columns of [`Data`], for the `query_as` check below.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
struct DataAs {
    utc: Timestamp,
    naive_date: Date,
    naive_time: Time,
    naive_dt: DateTime,
}

pub async fn test_type_conversions(client: &Client) -> Result<(), Error> {
    let utc: Timestamp = "2024-02-23T23:56:04.123456789Z".parse().unwrap();
    let naive_date: Date = "2024-02-23".parse().unwrap();
    let naive_time: Time = "23:56:04.123456789".parse().unwrap();
    let naive_dt: DateTime = "2024-02-23T23:56:04.123456789".parse().unwrap();

    let mut json_map = serde_json::Map::new();
    json_map.insert("id".to_string(), serde_json::Value::from(23));
    json_map.insert(
        "text".to_string(),
        serde_json::Value::from("Some Json Text"),
    );

    let data = Data {
        id: 1,
        id_none: None,
        id_opt: Some(2),
        name: "Name".to_string(),
        name_none: None,
        name_opt: Some("Some Name".to_string()),
        is_bool: true,
        utc,
        naive_date,
        naive_time,
        naive_dt,
        json: serde_json::Value::Object(json_map.clone()),
    };
    debug(&data);

    let d = data.clone();
    let params = params!(
        d.id,
        d.id_none,
        d.id_opt,
        d.name,
        d.name_none,
        d.name_opt,
        d.is_bool,
        d.utc,
        d.naive_date,
        d.naive_time,
        d.naive_dt,
        d.json
    );
    debug(&params);

    let mut ret: Vec<Result<Data, Error>> = client
        .execute_returning_map(
            r"INSERT INTO type_conversion
            (id, id_none, id_opt, name, name_none, name_opt, is_bool, utc,
            naive_date, naive_time, naive_dt, json)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
            RETURNING *",
            params,
        )
        .await?;
    assert_eq!(ret.len(), 1);
    let res: Data = ret.remove(0)?;
    assert_eq!(res, data);

    let slf: Data = client
        .query_map_one(
            "SELECT * FROM type_conversion WHERE id = $1",
            params!(data.id),
        )
        .await?;
    assert_eq!(slf, data);

    // The datetime columns round-trip through `query_as` via jiff's serde impls. The `json`
    // column cannot, because serde_rusqlite passes a TEXT column through as a string.
    let slf: DataAs = client
        .query_as_one(
            "SELECT utc, naive_date, naive_time, naive_dt FROM type_conversion WHERE id = $1",
            params!(data.id),
        )
        .await?;
    assert_eq!(slf.utc, data.utc);
    assert_eq!(slf.naive_date, data.naive_date);
    assert_eq!(slf.naive_time, data.naive_time);
    assert_eq!(slf.naive_dt, data.naive_dt);

    Ok(())
}
