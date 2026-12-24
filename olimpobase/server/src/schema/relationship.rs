//! Deciding how two relations are related, for resource embedding.
//!
//! The rules follow PostgREST: a relationship comes from a foreign key in
//! either direction or from a junction table whose primary key contains both
//! foreign keys. When more than one applies, the request must pick one with a
//! hint; guessing would silently return the wrong data.

use std::sync::Arc;

use axum::http::StatusCode;

use super::{ForeignKey, Relation, SchemaCache};
use crate::{error::ApiError, sql::qualified};

/// Pairs of `(left column, right column)` that must be equal.
pub type Pairs = Vec<(String, String)>;

#[derive(Clone, Debug)]
pub enum Join {
    /// `(origin column, target column)`.
    Direct(Pairs),
    Through {
        junction: Arc<Relation>,
        /// `(origin column, junction column)`.
        origin: Pairs,
        /// `(junction column, target column)`.
        target: Pairs,
    },
    /// The target rows are what `function` returns for the origin row, which
    /// it takes as a `row_type`. Both are quoted names.
    Computed { function: String, row_type: String },
}

#[derive(Clone, Debug)]
pub struct Relationship {
    pub target: Arc<Relation>,
    /// Embeds as an object rather than an array.
    pub to_one: bool,
    pub join: Join,
    /// Human readable identification, used in ambiguity errors.
    label: String,
}

fn pairs(left: &[String], right: &[String]) -> Pairs {
    left.iter().cloned().zip(right.iter().cloned()).collect()
}

fn is_on(fk: &ForeignKey, relation: &Relation) -> bool {
    fk.schema == relation.schema && fk.table == relation.name
}

fn refers_to(fk: &ForeignKey, relation: &Relation) -> bool {
    fk.ref_schema == relation.schema && fk.ref_table == relation.name
}

/// A hint names the constraint, one of its columns or the junction table.
fn hinted(fk: &ForeignKey, hint: &str) -> bool {
    fk.name == hint || (fk.columns.len() == 1 && fk.columns[0] == hint)
}

fn many_to_one(fk: &ForeignKey, target: &Arc<Relation>) -> Relationship {
    Relationship {
        target: Arc::clone(target),
        to_one: true,
        join: Join::Direct(pairs(&fk.columns, &fk.ref_columns)),
        label: fk.name.clone(),
    }
}

fn one_to_many(fk: &ForeignKey, target: &Arc<Relation>) -> Relationship {
    Relationship {
        target: Arc::clone(target),
        to_one: fk.unique,
        join: Join::Direct(pairs(&fk.ref_columns, &fk.columns)),
        label: fk.name.clone(),
    }
}

impl SchemaCache {
    /// Resolve `target!hint` as embedded from `origin`.
    pub fn relationship(&self, origin: &Relation, target: &str, hint: Option<&str>) -> Result<Relationship, ApiError> {
        // The row shape of a function result has no relationships of its own.
        let mut found = if !self.is_stored(origin) {
            Vec::new()
        } else if let Some(computed) = self.computed(origin, target, hint) {
            // Declared by the database author, so it overrides foreign keys.
            vec![computed]
        } else {
            match self.find(&origin.schema, target) {
                Some(relation) => self.candidates(origin, relation, hint),
                // Embedding through the foreign key itself: `author_id(name)`.
                None => self.by_foreign_key(origin, target),
            }
        };
        match found.len() {
            1 => Ok(found.swap_remove(0)),
            0 => Err(ApiError::Api {
                status: StatusCode::BAD_REQUEST,
                code: "PGRST200",
                message: format!(
                    "Could not find a relationship between '{}' and '{target}' in the schema cache",
                    origin.name
                ),
                details: None,
                hint: None,
            }),
            _ => Err(ApiError::Api {
                status: StatusCode::MULTIPLE_CHOICES,
                code: "PGRST201",
                message: format!(
                    "Could not embed because more than one relationship was found for '{}' and '{target}'",
                    origin.name
                ),
                details: Some(found.iter().map(|r| r.label.as_str()).collect::<Vec<_>>().join(", ")),
                hint: Some(format!("Disambiguate with '{target}!<constraint or column name>'")),
            }),
        }
    }

    fn computed(&self, origin: &Relation, name: &str, hint: Option<&str>) -> Option<Relationship> {
        let key = (origin.schema.clone(), origin.name.clone());
        let function = self.computed_relationships.get(&key)?.iter().find(|c| c.name == name && hint.is_none())?;
        let target = self.find(&function.target.0, &function.target.1)?;
        Some(Relationship {
            target: Arc::clone(target),
            to_one: function.to_one,
            join: Join::Computed {
                function: qualified(&function.schema, &function.name),
                row_type: qualified(&origin.schema, &origin.name),
            },
            label: function.name.clone(),
        })
    }

    fn by_foreign_key(&self, origin: &Relation, name: &str) -> Vec<Relationship> {
        self.foreign_keys
            .iter()
            .filter(|fk| is_on(fk, origin) && hinted(fk, name))
            .filter_map(|fk| Some(many_to_one(fk, self.find(&fk.ref_schema, &fk.ref_table)?)))
            // A view over the referenced table would make the name ambiguous.
            .filter(|found| found.target.is_table)
            .collect()
    }

    fn candidates(&self, origin: &Relation, target: &Arc<Relation>, hint: Option<&str>) -> Vec<Relationship> {
        let allows = |fk: &ForeignKey| hint.is_none_or(|h| hinted(fk, h));
        // On a self reference a hint selects the "children" direction; the
        // parent is reached by naming the column itself.
        let recursive_hint = hint.is_some() && origin.name == target.name && origin.schema == target.schema;
        let outgoing = self
            .foreign_keys
            .iter()
            .filter(|fk| !recursive_hint && is_on(fk, origin) && refers_to(fk, target) && allows(fk))
            .map(|fk| many_to_one(fk, target));
        let incoming = self
            .foreign_keys
            .iter()
            .filter(|fk| is_on(fk, target) && refers_to(fk, origin) && allows(fk))
            .map(|fk| one_to_many(fk, target));
        outgoing.chain(incoming).chain(self.many_to_many(origin, target, hint)).collect()
    }

    fn many_to_many<'a>(
        &'a self,
        origin: &'a Relation,
        target: &'a Arc<Relation>,
        hint: Option<&'a str>,
    ) -> impl Iterator<Item = Relationship> + 'a {
        let from_junction = move |first: &'a ForeignKey| {
            let junction = self.find(&first.schema, &first.table)?;
            let seconds = self.foreign_keys.iter().filter(move |second| {
                is_on(second, junction)
                    && refers_to(second, target)
                    && second.name != first.name
                    && first.columns.iter().chain(&second.columns).all(|c| junction.primary_key.contains(c))
                    && hint.is_none_or(|h| junction.name == h || hinted(first, h) || hinted(second, h))
            });
            Some(seconds.map(move |second| Relationship {
                target: Arc::clone(target),
                to_one: false,
                join: Join::Through {
                    junction: Arc::clone(junction),
                    origin: pairs(&first.ref_columns, &first.columns),
                    target: pairs(&second.columns, &second.ref_columns),
                },
                label: junction.name.clone(),
            }))
        };
        self.foreign_keys.iter().filter(move |fk| refers_to(fk, origin)).filter_map(from_junction).flatten()
    }
}
