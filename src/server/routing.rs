//! Ordered builders of each Nix system: a first choice followed by fallbacks.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Context, Result, ensure};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, Set, sea_query::OnConflict,
};
use serde::{Deserialize, Serialize};

use crate::server::{
    AppState,
    database::entities::{builder, job, system_fallback, system_map},
    workers::VerifiedBuilder,
};

/// One builder of a system. `overflow` lets a fallback take work while the builders before it are full.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Choice {
    pub name: String,
    #[serde(default)]
    pub overflow: bool,
}

impl Choice {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            overflow: false,
        }
    }
}

pub type Routes = BTreeMap<String, Vec<Choice>>;

/// Loads every system with its builders in order of preference.
pub async fn load(db: &impl ConnectionTrait) -> Result<Routes> {
    let mut routes = Routes::new();
    for row in system_map::Entity::find().all(db).await? {
        routes.insert(row.system, vec![Choice::new(row.builder_name)]);
    }
    for row in system_fallback::Entity::find()
        .order_by_asc(system_fallback::Column::System)
        .order_by_asc(system_fallback::Column::Position)
        .all(db)
        .await?
    {
        let choices = routes.entry(row.system).or_default();
        if choices.iter().all(|choice| choice.name != row.builder_name) {
            choices.push(Choice {
                name: row.builder_name,
                overflow: row.overflow,
            });
        }
    }
    Ok(routes)
}

/// Replaces the builders of `system`; an empty list unassigns it.
pub async fn store(db: &impl ConnectionTrait, system: &str, choices: &[Choice]) -> Result<()> {
    system_fallback::Entity::delete_many()
        .filter(system_fallback::Column::System.eq(system))
        .exec(db)
        .await?;
    let Some((first, fallbacks)) = choices.split_first() else {
        system_map::Entity::delete_many()
            .filter(system_map::Column::System.eq(system))
            .exec(db)
            .await?;
        return Ok(());
    };
    system_map::Entity::insert(system_map::ActiveModel {
        id: Set(uuid::Uuid::new_v4().to_string()),
        system: Set(system.into()),
        builder_name: Set(first.name.clone()),
    })
    .on_conflict(
        OnConflict::column(system_map::Column::System)
            .update_column(system_map::Column::BuilderName)
            .to_owned(),
    )
    .exec(db)
    .await?;
    for (position, choice) in fallbacks.iter().enumerate() {
        system_fallback::ActiveModel {
            id: Set(uuid::Uuid::new_v4().to_string()),
            system: Set(system.into()),
            builder_name: Set(choice.name.clone()),
            position: Set(position.try_into()?),
            overflow: Set(choice.overflow),
        }
        .insert(db)
        .await?;
    }
    Ok(())
}

/// Makes `name` serve exactly `systems`, joining the end of lists it is not yet in.
pub async fn assign(
    db: &impl ConnectionTrait,
    name: &str,
    systems: &BTreeSet<String>,
) -> Result<()> {
    let mut routes = load(db).await?;
    for (system, choices) in &mut routes {
        if !systems.contains(system) && choices.iter().any(|choice| choice.name == name) {
            choices.retain(|choice| choice.name != name);
            store(db, system, choices).await?;
        }
    }
    for system in systems {
        let choices = routes.entry(system.clone()).or_default();
        if choices.iter().all(|choice| choice.name != name) {
            choices.push(Choice::new(name));
            store(db, system, choices).await?;
        }
    }
    Ok(())
}

/// Puts `name` first and keeps the fallbacks; a promoted fallback swaps places with the old first choice.
pub fn promote(choices: &mut Vec<Choice>, name: &str) {
    match choices.iter().position(|choice| choice.name == name) {
        Some(index) => {
            choices.swap(0, index);
            choices[0].overflow = false;
        }
        None if choices.is_empty() => choices.push(Choice::new(name)),
        None => choices[0] = Choice::new(name),
    }
}

/// Checks a requested list: at least one builder, each named once, the first without `overflow`.
pub fn validate(choices: &[Choice]) -> Result<()> {
    let first = choices.first().context("name at least one builder")?;
    ensure!(
        !first.overflow,
        "the first builder {} cannot be an overflow fallback",
        first.name
    );
    let mut seen = BTreeSet::new();
    for choice in choices {
        crate::server::core::builder::validate_word(&choice.name)?;
        ensure!(
            seen.insert(&choice.name),
            "builder {} is listed twice",
            choice.name
        );
    }
    Ok(())
}

/// Names of the builders whose latest health check failed.
pub async fn unreachable(db: &impl ConnectionTrait) -> Result<BTreeSet<String>> {
    Ok(builder::Entity::find()
        .select_only()
        .column(builder::Column::Name)
        .filter(builder::Column::LastError.is_not_null())
        .into_tuple::<String>()
        .all(db)
        .await?
        .into_iter()
        .collect())
}

/// Counts the running jobs of each builder, leaving out `except`.
pub async fn loads(db: &impl ConnectionTrait, except: &str) -> Result<HashMap<String, usize>> {
    let mut loads = HashMap::new();
    for name in job::Entity::find()
        .select_only()
        .column(job::Column::Builder)
        .filter(job::Column::Status.eq("building"))
        .filter(job::Column::Builder.is_not_null())
        .filter(job::Column::Id.ne(except))
        .into_tuple::<String>()
        .all(db)
        .await?
    {
        *loads.entry(name).or_default() += 1;
    }
    Ok(loads)
}

/// What the scheduler knows about a builder when it picks one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Standing {
    pub reachable: bool,
    pub full: bool,
    pub overflow: bool,
}

/// Indexes of `standings`, given in order of preference, in the order to try them.
///
/// Unreachable builders come last. When the first reachable builder is full, the
/// first overflow fallback with room moves ahead of it.
pub fn order(standings: &[Standing]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..standings.len()).collect();
    order.sort_by_key(|index| !standings[*index].reachable);
    let room = order.iter().enumerate().position(|(place, index)| {
        let standing = standings[*index];
        standing.reachable && !standing.full && (place == 0 || standing.overflow)
    });
    if let Some(place) = room {
        let index = order.remove(place);
        order.insert(0, index);
    }
    order
}

/// Sorts the verified builders of `system` into the order to try them.
pub async fn rank(
    state: &AppState,
    system: &str,
    job: &str,
    mut bindings: Vec<VerifiedBuilder>,
) -> Result<Vec<VerifiedBuilder>> {
    let choices = load(&state.db).await?.remove(system).unwrap_or_default();
    let down = unreachable(&state.db).await?;
    let loads = loads(&state.db, job).await?;
    let place = |binding: &VerifiedBuilder| {
        choices
            .iter()
            .position(|choice| choice.name == binding.machine.name)
    };
    bindings.retain(|binding| place(binding).is_some());
    bindings.sort_by_key(|binding| place(binding));
    let standings: Vec<Standing> = bindings
        .iter()
        .map(|binding| {
            let name = &binding.machine.name;
            Standing {
                reachable: !down.contains(name),
                full: loads.get(name).copied().unwrap_or(0) >= binding.machine.jobs as usize,
                overflow: place(binding).is_some_and(|index| choices[index].overflow),
            }
        })
        .collect();
    let mut slots: Vec<Option<VerifiedBuilder>> = bindings.into_iter().map(Some).collect();
    Ok(order(&standings)
        .into_iter()
        .filter_map(|index| slots[index].take())
        .collect())
}

/// Leaves each system on one builder: the `pinned` one, else the first reachable, else the first.
pub fn narrow(
    routes: &Routes,
    down: &BTreeSet<String>,
    bindings: Vec<VerifiedBuilder>,
    pinned: Option<(&str, &str)>,
) -> Vec<VerifiedBuilder> {
    let serves = |system: &str, name: &str| {
        bindings
            .iter()
            .any(|binding| binding.machine.name == name && binding.machine.systems.contains(system))
    };
    let mut chosen: BTreeMap<String, String> = routes
        .iter()
        .filter_map(|(system, choices)| {
            if let Some((pin, name)) = pinned
                && pin == system
            {
                return Some((system.clone(), name.to_owned()));
            }
            let able = || choices.iter().filter(|choice| serves(system, &choice.name));
            able()
                .find(|choice| !down.contains(&choice.name))
                .or_else(|| able().next())
                .map(|choice| (system.clone(), choice.name.clone()))
        })
        .collect();
    if let Some((pin, name)) = pinned
        && serves(pin, name)
    {
        chosen.insert(pin.to_owned(), name.to_owned());
    }
    bindings
        .into_iter()
        .filter_map(|mut binding| {
            let name = binding.machine.name.clone();
            let keep = |system: &String| chosen.get(system) == Some(&name);
            binding.machine.systems.retain(keep);
            binding.capabilities.retain(|row| keep(&row.system));
            (!binding.machine.systems.is_empty()).then_some(binding)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const UP: Standing = Standing {
        reachable: true,
        full: false,
        overflow: false,
    };
    const DOWN: Standing = Standing {
        reachable: false,
        ..UP
    };
    const FULL: Standing = Standing { full: true, ..UP };
    const SPARE: Standing = Standing {
        overflow: true,
        ..UP
    };

    #[test]
    fn builders_are_tried_in_order_and_unreachable_ones_last() {
        assert_eq!(order(&[UP, UP, UP]), [0, 1, 2]);
        assert_eq!(order(&[DOWN, UP, UP]), [1, 2, 0]);
        assert_eq!(order(&[DOWN, DOWN]), [0, 1]);
        assert!(order(&[]).is_empty());
    }

    #[test]
    fn only_overflow_fallbacks_take_work_from_a_full_builder() {
        assert_eq!(order(&[FULL, UP]), [0, 1]);
        assert_eq!(order(&[FULL, SPARE]), [1, 0]);
        assert_eq!(order(&[FULL, UP, SPARE]), [2, 0, 1]);
        assert_eq!(order(&[UP, SPARE]), [0, 1]);
        assert_eq!(order(&[DOWN, FULL, SPARE]), [2, 1, 0]);
        let spare_down = Standing {
            reachable: false,
            ..SPARE
        };
        assert_eq!(order(&[FULL, spare_down]), [0, 1]);
    }

    #[test]
    fn promotion_swaps_fallbacks_and_replaces_the_first_choice() {
        let names = |choices: &[Choice]| {
            choices
                .iter()
                .map(|choice| choice.name.clone())
                .collect::<Vec<_>>()
        };
        let mut choices = vec![
            Choice::new("benq"),
            Choice::new("tron"),
            Choice::new("lama"),
        ];
        promote(&mut choices, "lama");
        assert_eq!(names(&choices), ["lama", "tron", "benq"]);
        promote(&mut choices, "nova");
        assert_eq!(names(&choices), ["nova", "tron", "benq"]);
        let mut empty = Vec::new();
        promote(&mut empty, "benq");
        assert_eq!(names(&empty), ["benq"]);
    }

    #[test]
    fn lists_need_distinct_builders_and_a_plain_first_choice() {
        let spare = Choice {
            overflow: true,
            ..Choice::new("tron")
        };
        assert!(validate(&[Choice::new("benq"), spare.clone()]).is_ok());
        assert!(validate(&[]).is_err());
        assert!(validate(&[spare]).is_err());
        assert!(validate(&[Choice::new("benq"), Choice::new("benq")]).is_err());
        assert!(validate(&[Choice::new("no spaces")]).is_err());
    }
}
