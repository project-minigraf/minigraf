use super::*;
use crate::query::datalog::executor::Answer;
use crate::query::datalog::matcher::{edn_to_entity_id, edn_to_value};
use crate::query::datalog::types::{DatalogUpdate, EdnValue, FindSpec, PseudoAttr, UpdateTime};
use crate::query::engine::meter::{HASH_ENTRY_OVERHEAD, Held, value_bytes};
use std::collections::HashMap;

pub(super) fn discover(executor: &DatalogExecutor, update: DatalogUpdate) -> Result<Vec<Fact>> {
    let mut work = Work {
        limit: update.max_work.literal(":max-work")?,
        used: 0,
    };
    work.charge(0)?;
    let max_writes = update.max_writes.literal(":max-writes")?;
    let Answer::Stream(mut stream) = executor.open_update(update.query.clone())? else {
        unreachable!("updates use the query engine");
    };
    let mut held = Held::new(stream.meter(), "Update delta");
    let mut bindings = Held::new(stream.meter(), "Update bindings");
    let mut facts = Vec::new();
    let mut seen = HashMap::new();
    while let Some(rows) = stream.next_rows()? {
        bindings.charge(
            size_of::<Vec<Vec<Value>>>()
                + rows
                    .iter()
                    .map(|row| size_of::<Vec<Value>>() + row.iter().map(value_bytes).sum::<usize>())
                    .sum::<usize>(),
        )?;
        for row in rows {
            for (templates, asserted) in [(&update.assertions, true), (&update.retractions, false)]
            {
                for template in templates {
                    let fact = instantiate(template, &row, &update, asserted)?;
                    let key = (
                        fact.entity,
                        fact.attribute.clone(),
                        crate::storage::index::encode_value(&fact.value),
                    );
                    if let Some(previous) = seen.get(&key) {
                        if *previous != asserted {
                            bail_coded!(ErrorCode::Qry018);
                        }
                        continue;
                    }
                    if facts.len() >= max_writes {
                        bail_coded!(ErrorCode::Qry017);
                    }
                    let bytes = size_of::<Fact>()
                        + fact.attribute.len()
                        + value_bytes(&fact.value)
                        + size_of_val(&key)
                        + key.1.len()
                        + key.2.len()
                        + size_of::<bool>()
                        + HASH_ENTRY_OVERHEAD;
                    held.charge(bytes)?;
                    held.reserve(facts.try_reserve(1), bytes, bytes)?;
                    held.reserve(seen.try_reserve(1), 0, bytes)?;
                    seen.insert(key, asserted);
                    facts.push(fact);
                }
            }
        }
        bindings.release();
    }
    Ok(facts)
}

fn instantiate(
    template: &[EdnValue; 3],
    row: &[Value],
    update: &DatalogUpdate,
    asserted: bool,
) -> Result<Fact> {
    let resolve = |term: &EdnValue| -> Result<Value> {
        if let Some(var) = term.as_variable() {
            let index = update
                .query
                .find
                .iter()
                .position(|f| matches!(f, FindSpec::Variable(v) if v == var))
                .ok_or_else(|| err_coded!(ErrorCode::Prs129, var))?;
            row.get(index)
                .cloned()
                .ok_or_else(|| err_coded!(ErrorCode::Qry020, "missing template binding"))
        } else {
            edn_to_value(term).map_err(|_| err_coded!(ErrorCode::Qry020, "value is not storable"))
        }
    };
    let entity = match resolve(&template[0])? {
        Value::Ref(e) => e,
        Value::Keyword(k) => edn_to_entity_id(&EdnValue::Keyword(k))
            .map_err(|_| err_coded!(ErrorCode::Qry020, "invalid entity"))?,
        _ => bail_coded!(ErrorCode::Qry020, "entity must be a Ref or keyword"),
    };
    let attribute = match resolve(&template[1])? {
        Value::Keyword(k) if PseudoAttr::from_keyword(&k).is_none() => k,
        _ => bail_coded!(ErrorCode::Qry020, "attribute must be a real keyword"),
    };
    let value = resolve(&template[2])?;
    if asserted {
        let time = |t: &Option<UpdateTime>, default| match t {
            Some(UpdateTime::Timestamp(t)) => *t,
            None => default,
            Some(UpdateTime::Slot(_)) => unreachable!("update slots were substituted"),
        };
        Ok(Fact::with_valid_time(
            entity,
            attribute,
            value,
            0,
            0,
            time(&update.valid_from, VALID_FROM_USE_TX_TIME),
            time(&update.valid_to, crate::graph::types::VALID_TIME_FOREVER),
        ))
    } else {
        Ok(Fact::retract(entity, attribute, value, 0))
    }
}

struct Work {
    limit: usize,
    used: usize,
}

impl Work {
    fn charge(&mut self, amount: usize) -> Result<()> {
        self.used = self
            .used
            .checked_add(amount)
            .filter(|n| *n <= self.limit)
            .ok_or_else(|| err_coded!(ErrorCode::Qry016))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_counter_boundaries() {
        let mut work = Work { limit: 0, used: 0 };
        work.charge(0).unwrap();
        assert_eq!(
            MinigrafError::from(work.charge(1).unwrap_err()).code(),
            "QRY-016"
        );
        assert_eq!(work.used, 0);
        let mut work = Work {
            limit: usize::MAX,
            used: usize::MAX - 1,
        };
        work.charge(1).unwrap();
        assert_eq!(work.used, usize::MAX);
        assert_eq!(
            MinigrafError::from(work.charge(1).unwrap_err()).code(),
            "QRY-016"
        );
        assert_eq!(work.used, usize::MAX);
    }
}
