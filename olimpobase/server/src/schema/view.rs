//! Foreign keys of views, inferred from the base columns they select.
//!
//! A view has no constraints of its own, but Postgres records in its rewrite
//! rule which column of which relation every output column comes from. A view
//! that carries all the columns of a foreign key (or of the columns it points
//! to) takes part in that relationship, as in PostgREST.

use std::collections::{HashMap, HashSet};

use super::ForeignKey;

/// Views selecting from views are followed this many levels.
const MAX_CHAIN: usize = 32;

/// One output column of a view that is a plain reference to a relation column.
#[derive(Debug, PartialEq, Eq)]
pub struct Origin {
    /// Position of the output column in the view, starting at 1.
    pub output: i16,
    pub relation: u32,
    pub column: i16,
}

/// A view or materialized view as the catalog describes it.
#[derive(Debug)]
pub struct View {
    pub schema: String,
    pub name: String,
    /// Column names, the first one being output 1.
    pub columns: Vec<String>,
    pub origins: Vec<Origin>,
}

/// A foreign key between tables, identified the way view origins are.
#[derive(Debug)]
pub struct KeyColumns {
    pub relation: u32,
    pub numbers: Vec<i16>,
    pub ref_relation: u32,
    pub ref_numbers: Vec<i16>,
}

/// Read the plain column references of the outer query of a `pg_rewrite`
/// action. A set operation (`union`) yields nothing: its columns come from
/// more than one place.
pub fn origins(action: &str) -> Vec<Origin> {
    let mut tokens = Tokens(action);
    let mut depth = 0_usize;
    let mut found = Vec::new();
    let mut in_targets = false;
    let mut entry = Entry::default();
    while let Some(token) = tokens.next() {
        match token {
            "{" => depth += 1,
            "}" => {
                if in_targets && depth == 2 {
                    found.extend(std::mem::take(&mut entry).origin());
                }
                depth = depth.saturating_sub(1);
            }
            ":setOperations" if depth == 1 && tokens.next() != Some("<>") => return Vec::new(),
            ":targetList" if depth == 1 => in_targets = true,
            // The next field of the outer query ends its target list.
            field if depth == 1 && field.starts_with(':') => in_targets = false,
            ":resno" if in_targets && depth == 2 => entry.output = tokens.number(),
            ":resorigtbl" if in_targets && depth == 2 => entry.relation = tokens.number(),
            ":resorigcol" if in_targets && depth == 2 => entry.column = tokens.number(),
            ":resjunk" if in_targets && depth == 2 => entry.junk = tokens.next() == Some("true"),
            _ => {}
        }
    }
    found
}

#[derive(Default)]
struct Entry {
    output: Option<i64>,
    relation: Option<i64>,
    column: Option<i64>,
    junk: bool,
}

impl Entry {
    fn origin(self) -> Option<Origin> {
        let origin = Origin {
            output: i16::try_from(self.output?).ok()?,
            relation: u32::try_from(self.relation?).ok().filter(|oid| *oid != 0)?,
            column: i16::try_from(self.column?).ok()?,
        };
        (!self.junk).then_some(origin)
    }
}

/// The words and brackets of a node tree. A backslash escapes the next
/// character, so names containing brackets or spaces stay one word.
struct Tokens<'a>(&'a str);

impl<'a> Iterator for Tokens<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        let text = self.0.trim_start();
        let first = text.chars().next()?;
        let mut end = text.len();
        if matches!(first, '{' | '}' | '(' | ')') {
            end = 1;
        } else {
            let mut escaped = false;
            for (i, ch) in text.char_indices() {
                if !escaped && (ch.is_whitespace() || matches!(ch, '{' | '}' | '(' | ')')) {
                    end = i;
                    break;
                }
                escaped = !escaped && ch == '\\';
            }
        }
        let (token, rest) = text.split_at(end);
        self.0 = rest;
        Some(token)
    }
}

impl Tokens<'_> {
    fn number(&mut self) -> Option<i64> {
        self.next()?.parse().ok()
    }
}

/// For every view, the name under which it exposes each table column, found
/// through any chain of views.
fn exposed_columns(views: &HashMap<u32, View>) -> HashMap<u32, HashMap<(u32, i16), String>> {
    fn resolve(views: &HashMap<u32, View>, relation: u32, column: i16, level: usize) -> Option<(u32, i16)> {
        let Some(view) = views.get(&relation) else { return Some((relation, column)) };
        let origin = view.origins.iter().find(|o| o.output == column)?;
        (level < MAX_CHAIN).then(|| resolve(views, origin.relation, origin.column, level + 1))?
    }
    views
        .iter()
        .map(|(oid, view)| {
            let mut columns = HashMap::new();
            for origin in &view.origins {
                let name = usize::try_from(origin.output - 1).ok().and_then(|i| view.columns.get(i));
                if let (Some(name), Some(base)) = (name, resolve(views, origin.relation, origin.column, 0)) {
                    columns.entry(base).or_insert_with(|| name.clone());
                }
            }
            (*oid, columns)
        })
        .collect()
}

/// The foreign keys `keys` imply for views, given the table level keys in the
/// same order as `keys`. A side is kept as the table itself or replaced by any
/// view that selects all of its columns; the table-to-table pair is not
/// repeated.
pub fn derive(views: &HashMap<u32, View>, keys: &[(KeyColumns, ForeignKey)]) -> Vec<ForeignKey> {
    let exposed = exposed_columns(views);
    let mut by_base: HashMap<u32, HashSet<u32>> = HashMap::new();
    for (view, columns) in &exposed {
        for (base, _) in columns.keys() {
            by_base.entry(*base).or_default().insert(*view);
        }
    }
    // Sides of a key: `None` is the table, `Some` a view with the columns renamed.
    let sides = |relation: u32, numbers: &[i16]| {
        let renamed = by_base.get(&relation).into_iter().flatten().filter_map(|view| {
            let names =
                numbers.iter().map(|n| exposed[view].get(&(relation, *n)).cloned()).collect::<Option<Vec<_>>>()?;
            Some(Some((&views[view], names)))
        });
        std::iter::once(None).chain(renamed).collect::<Vec<_>>()
    };
    let mut derived = Vec::new();
    for (columns, key) in keys {
        let targets = sides(columns.ref_relation, &columns.ref_numbers);
        for origin in sides(columns.relation, &columns.numbers) {
            for target in &targets {
                if origin.is_none() && target.is_none() {
                    continue;
                }
                let mut found = key.clone();
                if let Some((view, names)) = &origin {
                    (found.schema, found.table, found.columns) =
                        (view.schema.clone(), view.name.clone(), names.clone());
                }
                if let Some((view, names)) = target {
                    (found.ref_schema, found.ref_table, found.ref_columns) =
                        (view.schema.clone(), view.name.clone(), names.clone());
                }
                derived.push(found);
            }
        }
    }
    derived
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACTION: &str = "({QUERY :commandType 1 :rtable ({RANGETBLENTRY :eref {ALIAS :aliasname a\\ \\}b}}) \
        :targetList ({TARGETENTRY :expr {VAR :varno 1} :resno 1 :resname odd\\ \\}name :resorigtbl 5 :resorigcol 2 \
        :resjunk false} {TARGETENTRY :expr {FUNCEXPR :args ({TARGETENTRY :resno 9 :resorigtbl 7 :resorigcol 7})} \
        :resno 2 :resname x :resorigtbl 0 :resorigcol 0 :resjunk false} {TARGETENTRY :expr {VAR} :resno 3 \
        :resname hidden :resorigtbl 5 :resorigcol 1 :resjunk true}) :override 0 :setOperations <> :stmt_len 0})";

    #[test]
    fn reads_only_the_outer_plain_columns() {
        assert_eq!(origins(ACTION), [Origin { output: 1, relation: 5, column: 2 }]);
    }

    #[test]
    fn ignores_set_operations() {
        assert!(origins(&ACTION.replace(":setOperations <>", ":setOperations {SETOPERATIONSTMT}")).is_empty());
    }
}
