//! How a grant is written: its name, and one key, its function's kind, that holds the function,
//! as `{"name": "train", "job": {…}}`.

use std::collections::BTreeMap;
use std::fmt;

use serde::de::{self, DeserializeSeed, EnumAccess, IntoDeserializer, MapAccess, VariantAccess};
use serde::{Deserialize, Deserializer, Serialize};

use super::{Argument, JobFunction, Label, Name, Session};

/// Each is written as its `name`, an optional `help`, and one key, its function's kind, that holds
/// the function.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Grant {
    /// Unique among the role's grants.
    pub name: Name,
    /// The public description of the call, its payload and its result, shown to its caller. The
    /// body's source, its docstring and its keywords stay on the host.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub help: String,
    #[serde(flatten)]
    pub function: Function,
}

/// What a grant's function is, by its kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum Function {
    /// A job function, whose body each call runs on `target`, as a job that the caller follows.
    Job(JobFunction),
    /// A session, which leases runners.
    Session(Session),
    /// An output grant, which saves or locks the caller's output.
    Output(OutputMode),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum OutputMode {
    /// Replace the output and, with `--arg finalize=true`, lock it in the same call.
    Submit,
    /// Replace the output without locking it.
    Save,
    /// End work with the last output, even if there is none. Takes no payload.
    Finish,
}

/// A `def` of a file of the workflow's, which a host calls by its file and name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Body {
    pub file: Label,
    pub def: Name,
    /// The parameters that the caller gives, by name: the positional ones after the payload.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub arguments: BTreeMap<Name, Argument>,
}

macro_rules! keys {
    ($owner:ident, $key:ident { $($variant:ident: $name:literal, $optional:literal;)* }) => {
        #[derive(Clone, Copy)]
        enum $key {
            $($variant),*
        }

        impl $key {
            const fn written(self) -> (&'static str, bool) {
                match self {
                    $(Self::$variant => ($name, $optional)),*
                }
            }
        }

        impl $owner {
            fn key(written: &str) -> Option<$key> {
                match written {
                    $($name => Some($key::$variant),)*
                    _ => None,
                }
            }
        }
    };
}

keys! {
    Grant, Key {
        Name: "name", false;
        Help: "help", true;
    }
}

// The decoder has no `name` to give a grant that leaves it out.
const _: () = assert!(!Key::Name.written().1);

impl<'de> Deserialize<'de> for Grant {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(GrantVisitor)
    }
}

struct GrantVisitor;

impl<'de> de::Visitor<'de> for GrantVisitor {
    type Value = Grant;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a grant: its `name`, and one key, its function's kind")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Grant, A::Error> {
        let (name_key, _) = Key::Name.written();
        let (help_key, help_optional) = Key::Help.written();
        let mut name = None;
        let mut help = None;
        let mut function: Option<(String, Function)> = None;
        while let Some(key) = map.next_key::<String>()? {
            match Grant::key(&key) {
                Some(Key::Name) => {
                    if name.is_some() {
                        return Err(de::Error::duplicate_field(name_key));
                    }
                    name = Some(map.next_value()?);
                }
                Some(Key::Help) => {
                    if help.is_some() {
                        return Err(de::Error::duplicate_field(help_key));
                    }
                    help = Some(map.next_value()?);
                }
                None => {
                    if let Some((kind, _)) = &function {
                        return Err(de::Error::custom(format_args!(
                            "`{key}` follows `{kind}`, the function's kind: give a grant its \
                             `name` and one function"
                        )));
                    }
                    let read = Function::deserialize(Kind {
                        key: key.clone(),
                        map: &mut map,
                    })?;
                    function = Some((key, read));
                }
            }
        }
        let name = name.ok_or_else(|| de::Error::missing_field(name_key))?;
        let (_, function) = function.ok_or_else(|| {
            de::Error::custom("the grant gives no function: give one, under its kind's key")
        })?;
        let help = match help {
            Some(help) => help,
            None if help_optional => String::new(),
            None => return Err(de::Error::missing_field(help_key)),
        };
        Ok(Grant {
            name,
            help,
            function,
        })
    }
}

// A function's kind, read from a grant's key, and the function, from that key's value.
struct Kind<'m, A> {
    key: String,
    map: &'m mut A,
}

impl<'de, A: MapAccess<'de>> Deserializer<'de> for Kind<'_, A> {
    type Error = A::Error;

    fn deserialize_any<V: de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, A::Error> {
        visitor.visit_enum(self)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf option
        unit unit_struct newtype_struct seq tuple tuple_struct map struct enum identifier
        ignored_any
    }
}

impl<'de, A: MapAccess<'de>> EnumAccess<'de> for Kind<'_, A> {
    type Error = A::Error;
    type Variant = Self;

    fn variant_seed<V: DeserializeSeed<'de>>(self, seed: V) -> Result<(V::Value, Self), A::Error> {
        let key: de::value::StringDeserializer<A::Error> = self.key.clone().into_deserializer();
        Ok((seed.deserialize(key)?, self))
    }
}

impl<'de, A: MapAccess<'de>> VariantAccess<'de> for Kind<'_, A> {
    type Error = A::Error;

    fn unit_variant(self) -> Result<(), A::Error> {
        unreachable!("each of `Function`'s kinds holds one value")
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, A::Error> {
        self.map.next_value_seed(seed)
    }

    fn tuple_variant<V: de::Visitor<'de>>(
        self,
        _len: usize,
        _visitor: V,
    ) -> Result<V::Value, A::Error> {
        unreachable!("each of `Function`'s kinds holds one value")
    }

    fn struct_variant<V: de::Visitor<'de>>(
        self,
        _fields: &'static [&'static str],
        _visitor: V,
    ) -> Result<V::Value, A::Error> {
        unreachable!("each of `Function`'s kinds holds one value")
    }
}
