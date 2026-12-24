//! Turning a [`Catalog`] into the GraphQL types, with the names and shapes of
//! `pg_graphql`.

use std::collections::HashSet;

use serde_json::json;

use super::{
    catalog::{Catalog, Column, Function, Kind, Returns, Scalar, Table},
    introspection,
    naming::{self, lower_first},
    types::{FieldDef, InputDef, Resolve, Schema, TypeDef, TypeRef},
};

const SCALARS: [&str; 12] =
    ["Int", "Float", "String", "Boolean", "ID", "Cursor", "UUID", "BigInt", "BigFloat", "Date", "Datetime", "Time"];
/// Arguments of every collection; a function cannot use these names.
const COLLECTION_ARGUMENTS: [&str; 7] = ["first", "last", "before", "after", "offset", "filter", "orderBy"];

fn named(name: &str) -> TypeRef {
    TypeRef::named(name)
}

pub fn scalar_name(catalog: &Catalog, scalar: &Scalar) -> String {
    match scalar {
        Scalar::Int => "Int",
        Scalar::Float => "Float",
        Scalar::String => "String",
        Scalar::Boolean => "Boolean",
        Scalar::Uuid => "UUID",
        Scalar::BigInt => "BigInt",
        Scalar::BigFloat => "BigFloat",
        Scalar::Date => "Date",
        Scalar::Datetime => "Datetime",
        Scalar::Time => "Time",
        Scalar::Json => "JSON",
        Scalar::Opaque => "Opaque",
        Scalar::Enum(oid) => return catalog.enums.get(oid).map_or_else(|| "Opaque".into(), |e| e.name.clone()),
    }
    .to_owned()
}

fn kind_type(catalog: &Catalog, kind: &Kind) -> TypeRef {
    let element = TypeRef::named(scalar_name(catalog, &kind.scalar));
    if kind.array { element.list() } else { element }
}

fn output_type(catalog: &Catalog, column: &Column) -> TypeRef {
    let ty = kind_type(catalog, &column.kind);
    if column.not_null { ty.required() } else { ty }
}

fn collection_args(table: &Table) -> Vec<InputDef> {
    let name = &table.type_name;
    vec![
        InputDef::new("first", named("Int")),
        InputDef::new("last", named("Int")),
        InputDef::new("before", named("Cursor")),
        InputDef::new("after", named("Cursor")),
        InputDef::new("offset", named("Int")),
        InputDef::new("filter", TypeRef::named(format!("{name}Filter"))),
        InputDef::new("orderBy", TypeRef::named(format!("{name}OrderBy")).required().list()),
    ]
}

fn collection_field(catalog: &Catalog, name: impl Into<String>, table: usize, resolve: Resolve) -> FieldDef {
    let table = &catalog.tables[table];
    FieldDef::new(name, TypeRef::named(format!("{}Connection", table.type_name)))
        .resolving(resolve)
        .with(collection_args(table))
}

fn add_scalar_types(catalog: &Catalog, schema: &mut Schema) {
    for name in SCALARS.into_iter().chain(["JSON", "Opaque"]) {
        schema.types.insert(name.into(), TypeDef::Scalar);
    }
    let enumeration = |values: &[&str]| TypeDef::Enum { values: values.iter().map(|&v| v.into()).collect() };
    schema.types.insert(
        "OrderByDirection".into(),
        enumeration(&["AscNullsFirst", "AscNullsLast", "DescNullsFirst", "DescNullsLast"]),
    );
    schema.types.insert("FilterIs".into(), enumeration(&["NULL", "NOT_NULL"]));
    // Only the enums the role can reach: others may name private things.
    let columns = catalog.tables.iter().flat_map(|t| &t.columns).filter(|c| c.select || c.insert || c.update);
    let returns = catalog.functions.iter().filter_map(|f| match &f.returns {
        Returns::Scalar(kind) => Some(kind),
        Returns::Row(_) => None,
    });
    for kind in columns.map(|c| &c.kind).chain(returns) {
        if let Scalar::Enum(oid) = kind.scalar
            && let Some(found) = catalog.enums.get(&oid)
        {
            let values = found.values.iter().map(|(_, v)| v.clone()).collect();
            schema.types.insert(found.name.clone(), TypeDef::Enum { values });
        }
    }
}

/// `<Scalar>Filter`, or `<Scalar>ListFilter` for arrays.
fn filter_type(catalog: &Catalog, kind: &Kind, schema: &mut Schema) -> Option<String> {
    let scalar = &kind.scalar;
    let base = scalar_name(catalog, scalar);
    if *scalar == Scalar::Json || (kind.array && *scalar == Scalar::Opaque) {
        return None;
    }
    let name = if kind.array { format!("{base}ListFilter") } else { format!("{base}Filter") };
    if schema.types.contains_key(&name) {
        return Some(name);
    }
    let element = || TypeRef::named(base.clone());
    let list = || element().required().list();
    let mut fields = Vec::new();
    if kind.array {
        fields.extend(["contains", "containedBy", "eq", "overlaps"].map(|op| InputDef::new(op, list())));
    } else {
        fields.push(InputDef::new("eq", element()));
        if *scalar != Scalar::Opaque {
            fields.push(InputDef::new("in", list()));
        }
        if !matches!(scalar, Scalar::Boolean | Scalar::Opaque) {
            fields.push(InputDef::new("neq", element()));
        }
        if scalar.is_ordered() {
            fields.extend(["gt", "gte", "lt", "lte"].map(|op| InputDef::new(op, element())));
        }
        if *scalar == Scalar::String {
            let text = ["startsWith", "like", "ilike", "regex", "iregex"];
            fields.extend(text.map(|op| InputDef::new(op, element())));
        }
    }
    fields.push(InputDef::new("is", named("FilterIs")));
    schema.types.insert(name.clone(), TypeDef::Input { fields });
    Some(name)
}

fn node_type(catalog: &Catalog, index: usize, taken: &mut HashSet<String>) -> Vec<FieldDef> {
    let table = &catalog.tables[index];
    let mut fields = vec![FieldDef::new("nodeId", named("ID").required()).resolving(Resolve::NodeId)];
    taken.insert("nodeId".into());
    for (i, column) in table.columns.iter().enumerate().filter(|(_, c)| c.select) {
        if taken.insert(column.field.clone()) {
            fields.push(
                FieldDef::new(column.field.clone(), output_type(catalog, column))
                    .resolving(Resolve::Column(i))
                    .described(column.description.clone()),
            );
        }
    }
    fields
}

fn relation_fields(catalog: &Catalog, index: usize, taken: &mut HashSet<String>, fields: &mut Vec<FieldDef>) {
    let mut add = |name: &str, field: FieldDef| {
        if naming::is_name(name) && taken.insert(name.to_owned()) {
            fields.push(field);
        } else {
            tracing::warn!(field = name, table = %catalog.tables[index].name, "relationship not exposed: name in use");
        }
    };
    for (i, relationship) in catalog.relationships.iter().enumerate() {
        if relationship.from == index {
            let target = &catalog.tables[relationship.to];
            let ty = TypeRef::named(target.type_name.clone());
            let columns = &catalog.tables[index].columns;
            let certain = relationship.pairs.iter().all(|&(c, _)| columns[c].not_null);
            let ty = if certain { ty.required() } else { ty };
            add(&relationship.foreign_name, FieldDef::new(&relationship.foreign_name, ty).resolving(Resolve::ToOne(i)));
        }
        if relationship.to == index {
            let name = &relationship.local_name;
            let field = if relationship.unique {
                let ty = TypeRef::named(catalog.tables[relationship.from].type_name.clone());
                FieldDef::new(name, ty).resolving(Resolve::ToOne(i))
            } else {
                collection_field(catalog, name, relationship.from, Resolve::ToMany(i))
            };
            add(name, field);
        }
    }
}

fn add_table(catalog: &Catalog, index: usize, schema: &mut Schema) {
    let table = &catalog.tables[index];
    let name = &table.type_name;
    let node = || TypeRef::named(name.clone());

    let mut taken = HashSet::new();
    let mut fields = node_type(catalog, index, &mut taken);
    relation_fields(catalog, index, &mut taken, &mut fields);
    schema.types.insert(name.clone(), TypeDef::Object { fields, interfaces: vec!["Node".into()] });
    schema.tables.insert(name.clone(), (table.schema.clone(), table.name.clone()));

    let mut connection = vec![
        FieldDef::new("edges", TypeRef::named(format!("{name}Edge")).required().list().required()),
        FieldDef::new("pageInfo", named("PageInfo").required()),
    ];
    if table.total_count {
        connection.push(FieldDef::new("totalCount", named("Int").required()));
    }
    schema.types.insert(format!("{name}Connection"), TypeDef::object(connection));
    schema.types.insert(
        format!("{name}Edge"),
        TypeDef::object(vec![
            FieldDef::new("cursor", named("String").required()),
            FieldDef::new("node", node().required()),
        ]),
    );

    let mut filters = Vec::new();
    let mut orders = Vec::new();
    let mut inserts = Vec::new();
    let mut updates = Vec::new();
    for column in &table.columns {
        let field = &column.field;
        if column.select
            && !matches!(field.as_str(), "and" | "or" | "not" | "nodeId")
            && let Some(filter) = filter_type(catalog, &column.kind, schema)
        {
            filters.push(InputDef::new(field, TypeRef::named(filter)));
        }
        if column.select && !column.kind.array && column.kind.scalar.is_sortable() {
            orders.push(InputDef::new(field, named("OrderByDirection")));
        }
        if column.insert {
            inserts.push(InputDef::new(field, kind_type(catalog, &column.kind)));
        }
        if column.update {
            updates.push(InputDef::new(field, kind_type(catalog, &column.kind)));
        }
    }
    let filter_name = format!("{name}Filter");
    let inner = || TypeRef::named(filter_name.clone());
    schema
        .types
        .entry("IDFilter".into())
        .or_insert_with(|| TypeDef::Input { fields: vec![InputDef::new("eq", named("ID"))] });
    filters.push(InputDef::new("nodeId", named("IDFilter")));
    filters.push(InputDef::new("and", inner().required().list()));
    filters.push(InputDef::new("or", inner().required().list()));
    filters.push(InputDef::new("not", inner()));
    schema.types.insert(filter_name, TypeDef::Input { fields: filters });
    schema.types.insert(format!("{name}OrderBy"), TypeDef::Input { fields: orders });

    let response = || {
        TypeDef::object(vec![
            FieldDef::new("affectedCount", named("Int").required()),
            FieldDef::new("records", node().required().list().required()),
        ])
    };
    if table.insert {
        schema.types.insert(format!("{name}InsertInput"), TypeDef::Input { fields: inserts });
        schema.types.insert(format!("{name}InsertResponse"), response());
    }
    if table.update {
        schema.types.insert(format!("{name}UpdateInput"), TypeDef::Input { fields: updates });
        schema.types.insert(format!("{name}UpdateResponse"), response());
    }
    if table.delete {
        schema.types.insert(format!("{name}DeleteResponse"), response());
    }
}

fn at_most() -> InputDef {
    InputDef { default: Some(("1", json!(1))), ..InputDef::new("atMost", named("Int").required()) }
}

fn mutation_fields(catalog: &Catalog, index: usize) -> Vec<FieldDef> {
    let table = &catalog.tables[index];
    let name = &table.type_name;
    let response = |kind: &str| TypeRef::named(format!("{name}{kind}Response")).required();
    let filter = || InputDef::new("filter", TypeRef::named(format!("{name}Filter")));
    let mut fields = Vec::new();
    if table.insert {
        let objects = TypeRef::named(format!("{name}InsertInput")).required().list().required();
        fields.push(
            FieldDef::new(format!("insertInto{name}Collection"), response("Insert"))
                .resolving(Resolve::Insert(index))
                .with(vec![InputDef::new("objects", objects)]),
        );
    }
    if table.update {
        let set = TypeRef::named(format!("{name}UpdateInput")).required();
        fields.push(
            FieldDef::new(format!("update{name}Collection"), response("Update"))
                .resolving(Resolve::Update(index))
                .with(vec![InputDef::new("set", set), filter(), at_most()]),
        );
    }
    if table.delete {
        fields.push(
            FieldDef::new(format!("deleteFrom{name}Collection"), response("Delete"))
                .resolving(Resolve::Delete(index))
                .with(vec![filter(), at_most()]),
        );
    }
    fields
}

fn function_field(catalog: &Catalog, index: usize) -> Option<FieldDef> {
    let function: &Function = &catalog.functions[index];
    let mut args: Vec<InputDef> = function
        .args
        .iter()
        .map(|a| {
            let ty = kind_type(catalog, &a.kind);
            let ty = if a.has_default { ty } else { ty.required() };
            InputDef::new(&a.field, ty)
        })
        .collect();
    let resolve = Resolve::Function(index);
    let field = match &function.returns {
        Returns::Scalar(kind) => {
            let ty = kind_type(catalog, kind);
            let ty = if function.set { ty.list() } else { ty };
            FieldDef::new(&function.field, ty).resolving(resolve)
        }
        Returns::Row(table) if function.set => {
            if args.iter().any(|a| COLLECTION_ARGUMENTS.contains(&a.name.as_str())) {
                return None;
            }
            let mut field = collection_field(catalog, &function.field, *table, resolve);
            args.append(&mut field.args);
            field
        }
        Returns::Row(table) => {
            FieldDef::new(&function.field, TypeRef::named(catalog.tables[*table].type_name.clone())).resolving(resolve)
        }
    };
    Some(field.with(args).described(function.description.clone()))
}

pub fn schema(catalog: &Catalog) -> Schema {
    let mut schema = Schema::default();
    add_scalar_types(catalog, &mut schema);

    let flag = |name: &str| FieldDef::new(name, named("Boolean").required());
    schema.types.insert(
        "PageInfo".into(),
        TypeDef::object(vec![
            flag("hasNextPage"),
            flag("hasPreviousPage"),
            FieldDef::new("startCursor", named("String")),
            FieldDef::new("endCursor", named("String")),
        ]),
    );
    let possible = catalog.tables.iter().map(|t| t.type_name.clone()).collect();
    let node_id = FieldDef::new("nodeId", named("ID").required());
    schema.types.insert("Node".into(), TypeDef::Interface { fields: vec![node_id], possible });

    let mut query = vec![
        FieldDef::new("node", named("Node"))
            .resolving(Resolve::Node)
            .with(vec![InputDef::new("nodeId", named("ID").required())]),
    ];
    let mut mutation = Vec::new();
    for (index, table) in catalog.tables.iter().enumerate() {
        add_table(catalog, index, &mut schema);
        let name = format!("{}Collection", lower_first(&table.type_name));
        query.push(collection_field(catalog, name, index, Resolve::Collection(index)));
        mutation.extend(mutation_fields(catalog, index));
    }
    for (index, function) in catalog.functions.iter().enumerate() {
        let root = if function.volatile { &mut mutation } else { &mut query };
        match function_field(catalog, index) {
            Some(field) if !root.iter().any(|f| f.name == field.name) => root.push(field),
            _ => tracing::warn!(function = %function.name, "function not exposed: unusable or repeated name"),
        }
    }
    introspection::add_types(&mut schema, &mut query);
    schema.types.insert("Query".into(), TypeDef::object(query));
    if !mutation.is_empty() {
        schema.types.insert("Mutation".into(), TypeDef::object(mutation));
    }
    prune_empty(&mut schema);
    schema
}

/// GraphQL forbids input objects without fields, which happens to a table
/// with nothing sortable.
fn prune_empty(schema: &mut Schema) {
    let empty: Vec<String> = schema
        .types
        .iter()
        .filter(|(_, t)| matches!(t, TypeDef::Input { fields } if fields.is_empty()))
        .map(|(name, _)| name.clone())
        .collect();
    for name in empty {
        schema.types.remove(&name);
        for ty in schema.types.values_mut() {
            if let TypeDef::Object { fields, .. } = ty {
                for field in fields {
                    field.args.retain(|a| a.ty.name() != name);
                }
            }
        }
    }
}
