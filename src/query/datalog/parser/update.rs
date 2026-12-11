use super::*;
use std::collections::HashSet;

pub(super) fn parse_update(elements: &[EdnValue]) -> Result<DatalogCommand> {
    let [EdnValue::Vector(items)] = elements else {
        bail_coded!(ErrorCode::Prs126);
    };
    let mut update = DatalogUpdate {
        query: DatalogQuery::new(Vec::new(), Vec::new()),
        assertions: Vec::new(),
        retractions: Vec::new(),
        max_work: Count::Literal(0),
        max_writes: Count::Literal(0),
        valid_from: None,
        valid_to: None,
    };
    let mut seen = Vec::new();
    let mut query_items = Vec::new();
    let mut rest = items.as_slice();
    while let Some((item, tail)) = rest.split_first() {
        let Some(keyword) = item.as_keyword() else {
            bail_coded!(ErrorCode::Prs126);
        };
        if seen.contains(&keyword) {
            bail_coded!(ErrorCode::Prs127, format_args!("duplicate {keyword}"));
        }
        seen.push(keyword);
        rest = tail;
        read_section(&mut update, &mut query_items, keyword, &mut rest)?;
    }
    for required in [":where", ":max-work", ":max-writes"] {
        if !seen.contains(&required) {
            bail_coded!(ErrorCode::Prs127, format_args!("missing {required}"));
        }
    }
    if update.assertions.is_empty() && update.retractions.is_empty() {
        bail_coded!(ErrorCode::Prs127, "requires at least one template");
    }
    let DatalogCommand::Query(query) = parse_query(&[EdnValue::Vector(query_items)])? else {
        unreachable!();
    };
    update.query = query;
    project_templates(
        &mut update.query,
        update.assertions.iter().chain(&update.retractions),
    )?;
    Ok(DatalogCommand::Update(Box::new(update)))
}

fn read_section(
    update: &mut DatalogUpdate,
    query: &mut Vec<EdnValue>,
    keyword: &str,
    rest: &mut &[EdnValue],
) -> Result<()> {
    match keyword {
        ":assert" => update.assertions = parse_templates(take_value(rest)?)?,
        ":retract" => update.retractions = parse_templates(take_value(rest)?)?,
        ":max-work" => update.max_work = parse_cap(take_value(rest)?, keyword)?,
        ":max-writes" => update.max_writes = parse_cap(take_value(rest)?, keyword)?,
        ":valid-from" => update.valid_from = Some(parse_time(take_value(rest)?)?),
        ":valid-to" => update.valid_to = Some(parse_time(take_value(rest)?)?),
        _ => read_query_section(query, keyword, rest)?,
    }
    Ok(())
}

fn read_query_section(
    query: &mut Vec<EdnValue>,
    keyword: &str,
    rest: &mut &[EdnValue],
) -> Result<()> {
    query.push(EdnValue::Keyword(keyword.to_string()));
    match keyword {
        ":where" => {
            let end = rest
                .iter()
                .position(|v| v.as_keyword().is_some())
                .unwrap_or(rest.len());
            if end == 0 {
                bail_coded!(ErrorCode::Prs126);
            }
            let (clauses, tail) = rest.split_at(end);
            query.extend_from_slice(clauses);
            *rest = tail;
        }
        ":any-valid-time" => {}
        ":valid-at" | ":query-memory-limit" | ":max-derived-facts" | ":max-iterations" => {
            query.push(take_value(rest)?.clone());
        }
        _ => bail_coded!(ErrorCode::Prs126),
    }
    Ok(())
}

fn take_value<'a>(rest: &mut &'a [EdnValue]) -> Result<&'a EdnValue> {
    let (value, tail) = rest
        .split_first()
        .ok_or_else(|| err_coded!(ErrorCode::Prs126))?;
    *rest = tail;
    Ok(value)
}

fn parse_templates(value: &EdnValue) -> Result<Vec<[EdnValue; 3]>> {
    let EdnValue::Vector(templates) = value else {
        bail_coded!(ErrorCode::Prs128);
    };
    templates
        .iter()
        .map(|template| {
            let EdnValue::Vector(parts) = template else {
                bail_coded!(ErrorCode::Prs128);
            };
            let [entity, attribute, value] = parts.as_slice() else {
                bail_coded!(ErrorCode::Prs128);
            };
            Ok([entity.clone(), attribute.clone(), value.clone()])
        })
        .collect()
}

fn parse_cap(value: &EdnValue, keyword: &str) -> Result<Count> {
    match value {
        EdnValue::Integer(n) if *n >= 0 => {
            Ok(Count::Literal(usize::try_from(*n).unwrap_or(usize::MAX)))
        }
        EdnValue::BindSlot(name) => Ok(Count::Slot(name.clone())),
        _ => bail_coded!(ErrorCode::Prs115, keyword, "invalid cap"),
    }
}

fn parse_time(value: &EdnValue) -> Result<UpdateTime> {
    match value {
        EdnValue::String(s) => Ok(UpdateTime::Timestamp(parse_timestamp(s)?)),
        EdnValue::BindSlot(name) => Ok(UpdateTime::Slot(name.clone())),
        _ => bail_coded!(ErrorCode::Prs126),
    }
}

fn project_templates<'a>(
    query: &mut DatalogQuery,
    templates: impl Iterator<Item = &'a [EdnValue; 3]>,
) -> Result<()> {
    let bound: HashSet<_> = query
        .where_clauses
        .iter()
        .flat_map(outer_vars_from_clause)
        .collect();
    for term in templates.flatten() {
        if let Some(var) = term.as_variable() {
            if !bound.contains(var) {
                bail_coded!(ErrorCode::Prs129, var);
            }
            let spec = FindSpec::Variable(var.to_string());
            if !query.find.contains(&spec) {
                query.find.push(spec);
            }
        }
    }
    Ok(())
}
