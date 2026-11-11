use anyhow::{Result, bail, ensure};
use luna::{Context, Table, Value};
use serde_json::{Map, Number, Value as Json};

pub fn to_json<'gc>(ctx: Context<'gc>, value: Value<'gc>) -> Result<Json> {
    convert(ctx, value, 0, &mut 0, &mut 0)
}

fn convert<'gc>(
    ctx: Context<'gc>,
    value: Value<'gc>,
    depth: usize,
    entries: &mut usize,
    bytes: &mut usize,
) -> Result<Json> {
    ensure!(
        depth <= 24,
        "configuration nesting exceeds 24 levels or contains a cycle"
    );
    *entries += 1;
    ensure!(*entries <= 8192, "configuration exceeds 8192 values");
    Ok(match value {
        Value::Nil => Json::Null,
        Value::Boolean(value) => Json::Bool(value),
        Value::Integer(value) => Json::Number(value.into()),
        Value::Number(value) => Json::Number(
            Number::from_f64(value)
                .ok_or_else(|| anyhow::anyhow!("configuration number must be finite"))?,
        ),
        Value::String(value) => {
            *bytes = bytes.saturating_add(value.as_bytes().len());
            ensure!(*bytes <= 1024 * 1024, "configuration strings exceed 1 MiB");
            Json::String(std::str::from_utf8(value.as_bytes())?.into())
        }
        Value::Table(table) => {
            ensure!(
                table.metatable().is_none(),
                "configuration data must not have metatables"
            );
            let mut array = std::collections::BTreeMap::new();
            let mut object = Map::new();
            for (key, value) in table.iter(ctx) {
                let value = convert(ctx, value, depth + 1, entries, bytes)?;
                match key {
                    Value::Integer(index) if (1..=8192).contains(&index) => {
                        array.insert(index, value);
                    }
                    Value::String(key) => {
                        *bytes = bytes.saturating_add(key.as_bytes().len());
                        ensure!(*bytes <= 1024 * 1024, "configuration strings exceed 1 MiB");
                        object.insert(std::str::from_utf8(key.as_bytes())?.into(), value);
                    }
                    _ => bail!("configuration keys must be strings or contiguous positive indices"),
                }
            }
            if array.is_empty() {
                Json::Object(object)
            } else {
                ensure!(
                    object.is_empty() && array.keys().copied().eq(1..=array.len() as i64),
                    "configuration arrays must be dense and cannot contain named fields"
                );
                Json::Array(array.into_values().collect())
            }
        }
        _ => bail!("configuration values must be plain data, not functions, threads or userdata"),
    })
}

pub fn from_json<'gc>(ctx: Context<'gc>, value: &Json) -> Value<'gc> {
    match value {
        Json::Null => Value::Nil,
        Json::Bool(value) => Value::Boolean(*value),
        Json::Number(value) => value
            .as_i64()
            .map(Value::Integer)
            .unwrap_or_else(|| Value::Number(value.as_f64().unwrap())),
        Json::String(value) => Value::String(ctx.intern(value.as_bytes())),
        Json::Array(values) => {
            let table = Table::new(&ctx);
            for (index, value) in values.iter().enumerate() {
                table
                    .set(ctx, index as i64 + 1, from_json(ctx, value))
                    .unwrap();
            }
            Value::Table(table)
        }
        Json::Object(values) => {
            let table = Table::new(&ctx);
            for (key, value) in values {
                table.set(ctx, key.as_str(), from_json(ctx, value)).unwrap();
            }
            Value::Table(table)
        }
    }
}
