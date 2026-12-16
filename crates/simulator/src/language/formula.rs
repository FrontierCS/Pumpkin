//! Each assignment contributes one value to the result, so a later operation
//! that loses information cannot hide an incorrect intermediate value.

use std::fmt::Write as _;

use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Operation {
    Affine,
    Floor,
    Remainder,
    Branch,
    Sort,
    Comprehension,
    Union,
    Float,
    Keyword,
    Json,
}

pub(super) struct Formula {
    pub operations: Vec<Operation>,
    pub values: Vec<i64>,
    pub source: String,
}

impl Formula {
    pub(super) fn generate(bytes: &[u8], flip: bool) -> Self {
        let mut value = i64::from(bytes[0]) - 128;
        let mut values = vec![value];
        let mut operations = Vec::new();
        let mut source = format!(
            r#"load("//options.star", enabled = "FLIP")

def shift(x: int, *, by: int = 1) -> int:
    return x + by

def series() -> list[int]:
    x0 = {value}
"#
        );
        let count = 2 + usize::from(bytes[1] % 7);
        for (i, &draw) in bytes[2..2 + count].iter().enumerate() {
            let op = Operation::draw(draw);
            let operand = 2 + i64::from(draw / 32);
            let expr = op.expression(i, operand);
            writeln!(source, "    x{} = {expr}", i + 1).unwrap();
            value = op.result(value, operand, flip);
            values.push(value);
            operations.push(op);
        }
        let names: Vec<_> = (0..=count).map(|i| format!("x{i}")).collect();
        writeln!(source, "    return [{}]", names.join(", ")).unwrap();
        Self {
            operations,
            values,
            source,
        }
    }
}

impl Operation {
    fn draw(byte: u8) -> Self {
        use Operation::{
            Affine, Branch, Comprehension, Float, Floor, Json, Keyword, Remainder, Sort, Union,
        };
        let choices = [
            Affine,
            Floor,
            Remainder,
            Branch,
            Sort,
            Comprehension,
            Union,
            Float,
            Keyword,
            Json,
        ];
        choices[usize::from(byte) % choices.len()]
    }

    fn expression(self, i: usize, by: i64) -> String {
        match self {
            Self::Affine => format!("0x2 * x{i} - 0o{by:o}"),
            Self::Floor => format!("x{i} // {by}"),
            Self::Remainder => format!("x{i} % {by}"),
            Self::Branch => format!("-x{i} if enabled and x{i} not in [0] else (x{i} or {by})"),
            Self::Sort => format!("sorted([x{i}, {by}, -{by}])[0]"),
            Self::Comprehension => {
                format!("[x + n for x in [x{i}] for n in ({by}, 0) if n > 0][-1]")
            }
            Self::Union => format!(r#"({{"v": 0}} | {{k: x{i} - {by} for k in ["v"]}}).get("v")"#),
            Self::Float => format!("int(float(x{i}) / 2.0)"),
            Self::Keyword => format!(r#"shift(x{i}, **{{"by": {by}}})"#),
            Self::Json => format!(r#"json.decode(json.encode({{"items": (x{i},)}}))["items"][0]"#),
        }
    }

    fn result(self, value: i64, by: i64, flip: bool) -> i64 {
        match self {
            Self::Affine => 2 * value - by,
            Self::Floor => value.div_euclid(by),
            Self::Remainder => value.rem_euclid(by),
            Self::Branch if value == 0 => by,
            Self::Branch if flip => -value,
            Self::Branch | Self::Json => value,
            Self::Sort => value.min(-by),
            Self::Comprehension | Self::Keyword => value + by,
            Self::Union => value - by,
            Self::Float => value / 2,
        }
    }
}
