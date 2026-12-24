//! `__schema` and `__type`, answered from the same types that execute.

use serde_json::{Map, Value, json};

use super::{
    collect::Selected,
    types::{FieldDef, InputDef, Resolve, Schema, TypeDef, TypeRef},
};

const TYPE_KINDS: [&str; 8] = ["SCALAR", "OBJECT", "INTERFACE", "UNION", "ENUM", "INPUT_OBJECT", "LIST", "NON_NULL"];
const LOCATIONS: [&str; 19] = [
    "QUERY",
    "MUTATION",
    "SUBSCRIPTION",
    "FIELD",
    "FRAGMENT_DEFINITION",
    "FRAGMENT_SPREAD",
    "INLINE_FRAGMENT",
    "VARIABLE_DEFINITION",
    "SCHEMA",
    "SCALAR",
    "OBJECT",
    "FIELD_DEFINITION",
    "ARGUMENT_DEFINITION",
    "INTERFACE",
    "UNION",
    "ENUM",
    "ENUM_VALUE",
    "INPUT_OBJECT",
    "INPUT_FIELD_DEFINITION",
];

fn named(name: &str) -> TypeRef {
    TypeRef::named(name)
}

fn text(name: &str) -> FieldDef {
    FieldDef::new(name, named("String"))
}

fn required(name: &str, type_name: &str) -> FieldDef {
    FieldDef::new(name, named(type_name).required())
}

fn list(name: &str, type_name: &str) -> FieldDef {
    FieldDef::new(name, named(type_name).required().list())
}

fn deprecated_argument() -> Vec<InputDef> {
    vec![InputDef { default: Some(("false", json!(false))), ..InputDef::new("includeDeprecated", named("Boolean")) }]
}

/// Add the meta types and the two root fields that reach them.
pub fn add_types(schema: &mut Schema, query: &mut Vec<FieldDef>) {
    let mut object = |name: &str, fields: Vec<FieldDef>| {
        schema.types.insert(name.into(), TypeDef::object(fields));
    };
    object(
        "__Schema",
        vec![
            text("description"),
            FieldDef::new("types", named("__Type").required().list().required()),
            required("queryType", "__Type"),
            FieldDef::new("mutationType", named("__Type")),
            FieldDef::new("subscriptionType", named("__Type")),
            FieldDef::new("directives", named("__Directive").required().list().required()),
        ],
    );
    object(
        "__Type",
        vec![
            required("kind", "__TypeKind"),
            text("name"),
            text("description"),
            text("specifiedByURL"),
            list("fields", "__Field").with(deprecated_argument()),
            list("interfaces", "__Type"),
            list("possibleTypes", "__Type"),
            list("enumValues", "__EnumValue").with(deprecated_argument()),
            list("inputFields", "__InputValue").with(deprecated_argument()),
            FieldDef::new("ofType", named("__Type")),
            FieldDef::new("isOneOf", named("Boolean")),
        ],
    );
    object(
        "__Field",
        vec![
            required("name", "String"),
            text("description"),
            FieldDef::new("args", named("__InputValue").required().list().required()).with(deprecated_argument()),
            required("type", "__Type"),
            required("isDeprecated", "Boolean"),
            text("deprecationReason"),
        ],
    );
    object(
        "__InputValue",
        vec![
            required("name", "String"),
            text("description"),
            required("type", "__Type"),
            text("defaultValue"),
            required("isDeprecated", "Boolean"),
            text("deprecationReason"),
        ],
    );
    object(
        "__EnumValue",
        vec![
            required("name", "String"),
            text("description"),
            required("isDeprecated", "Boolean"),
            text("deprecationReason"),
        ],
    );
    object(
        "__Directive",
        vec![
            required("name", "String"),
            text("description"),
            FieldDef::new("locations", named("__DirectiveLocation").required().list().required()),
            FieldDef::new("args", named("__InputValue").required().list().required()).with(deprecated_argument()),
            required("isRepeatable", "Boolean"),
        ],
    );
    let values = |all: &[&str]| TypeDef::Enum { values: all.iter().map(|&v| v.into()).collect() };
    schema.types.insert("__TypeKind".into(), values(&TYPE_KINDS));
    schema.types.insert("__DirectiveLocation".into(), values(&LOCATIONS));
    query.push(required("__schema", "__Schema").resolving(Resolve::Schema));
    query.push(
        FieldDef::new("__type", named("__Type"))
            .resolving(Resolve::Type)
            .with(vec![InputDef::new("name", named("String").required())]),
    );
}

struct Directive {
    name: &'static str,
    locations: &'static [&'static str],
    args: Vec<InputDef>,
}

fn directives() -> [Directive; 2] {
    let condition = || vec![InputDef::new("if", named("Boolean").required())];
    let locations = &["FIELD", "FRAGMENT_SPREAD", "INLINE_FRAGMENT"];
    [
        Directive { name: "include", locations, args: condition() },
        Directive { name: "skip", locations, args: condition() },
    ]
}

/// A value of one of the meta types.
enum Meta<'a> {
    Schema,
    Type(TypeRef),
    Field(&'a FieldDef),
    Input(&'a InputDef),
    EnumValue(&'a str),
    Directive(&'a Directive),
}

pub fn schema(types: &Schema, selections: &[Selected]) -> Value {
    Walk(types).object(&Meta::Schema, selections)
}

pub fn named_type(types: &Schema, name: &str, selections: &[Selected]) -> Value {
    match types.get(name) {
        Some(_) => Walk(types).object(&Meta::Type(named(name)), selections),
        None => Value::Null,
    }
}

struct Walk<'s>(&'s Schema);

impl<'s> Walk<'s> {
    fn object(&self, value: &Meta<'_>, selections: &[Selected]) -> Value {
        let mut out = Map::new();
        for selected in selections {
            out.insert(selected.key.clone(), self.field(value, selected));
        }
        Value::Object(out)
    }

    fn many<'a>(&self, all: impl Iterator<Item = Meta<'a>>, selected: &Selected) -> Value {
        Value::Array(all.map(|meta| self.object(&meta, &selected.children)).collect())
    }

    fn type_of(&self, name: &str, selected: &Selected) -> Value {
        match self.0.get(name) {
            Some(_) => self.object(&Meta::Type(named(name)), &selected.children),
            None => Value::Null,
        }
    }

    fn field(&self, value: &Meta<'_>, selected: &Selected) -> Value {
        let one = |meta: Meta<'_>| self.object(&meta, &selected.children);
        let inputs = |args: &[InputDef]| self.many(args.iter().map(Meta::Input), selected);
        match (value, selected.name.as_str()) {
            (_, "__typename") => Value::String(selected.type_name.clone()),
            (Meta::Schema, "types") => self.many(self.0.types.keys().map(|n| Meta::Type(named(n))), selected),
            (Meta::Schema, "queryType") => self.type_of("Query", selected),
            (Meta::Schema, "mutationType") => self.type_of("Mutation", selected),
            (Meta::Schema, "directives") => self.many(directives().iter().map(Meta::Directive), selected),
            (Meta::Type(ty), name) => self.type_field(ty, name, selected),
            (Meta::Field(f), "name") => json!(f.name),
            (Meta::Field(f), "description") => json!(f.description),
            (Meta::Field(f), "args") => inputs(&f.args),
            (Meta::Field(f), "type") => one(Meta::Type(f.ty.clone())),
            (Meta::Input(i), "name") => json!(i.name),
            (Meta::Input(i), "type") => one(Meta::Type(i.ty.clone())),
            (Meta::Input(i), "defaultValue") => json!(i.default.as_ref().map(|d| d.0)),
            (Meta::EnumValue(v), "name") => json!(v),
            (Meta::Directive(d), "name") => json!(d.name),
            (Meta::Directive(d), "locations") => json!(d.locations),
            (Meta::Directive(d), "args") => inputs(&d.args),
            (_, "isDeprecated" | "isRepeatable") => Value::Bool(false),
            _ => Value::Null,
        }
    }

    fn type_field(&self, ty: &TypeRef, name: &str, selected: &Selected) -> Value {
        let type_name = match ty {
            TypeRef::Named(type_name) => type_name,
            TypeRef::List(inner) | TypeRef::NonNull(inner) => {
                return match name {
                    "kind" if matches!(ty, TypeRef::List(_)) => json!("LIST"),
                    "kind" => json!("NON_NULL"),
                    "ofType" => self.object(&Meta::Type((**inner).clone()), &selected.children),
                    _ => Value::Null,
                };
            }
        };
        let Some(definition) = self.0.get(type_name) else { return Value::Null };
        let types = |names: &'s [String]| self.many(names.iter().map(|n| Meta::Type(named(n))), selected);
        match (name, definition) {
            ("kind", _) => json!(definition.kind()),
            ("name", _) => json!(type_name),
            ("fields", TypeDef::Object { fields, .. } | TypeDef::Interface { fields, .. }) => {
                self.many(fields.iter().filter(|f| !f.name.starts_with("__")).map(Meta::Field), selected)
            }
            ("interfaces", TypeDef::Object { interfaces, .. }) => types(interfaces),
            ("interfaces", TypeDef::Interface { .. }) => json!([]),
            ("possibleTypes", TypeDef::Interface { possible, .. }) => types(possible),
            ("enumValues", TypeDef::Enum { values }) => self.many(values.iter().map(|v| Meta::EnumValue(v)), selected),
            ("inputFields", TypeDef::Input { fields }) => self.many(fields.iter().map(Meta::Input), selected),
            _ => Value::Null,
        }
    }
}
