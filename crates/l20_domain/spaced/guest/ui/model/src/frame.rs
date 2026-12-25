use std::{fmt, str::FromStr};

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct FrameToken {
    pub boot_epoch: u64,
    pub seq: u64,
}

impl fmt::Display for FrameToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "frame_{}_{}", self.boot_epoch, self.seq)
    }
}

impl FromStr for FrameToken {
    type Err = InvalidFrameToken;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (epoch, seq) = value
            .strip_prefix("frame_")
            .and_then(|s| s.split_once('_'))
            .ok_or(InvalidFrameToken)?;
        let parse = |part: &str| {
            if part.is_empty()
                || !part.bytes().all(|b| b.is_ascii_digit())
                || (part.len() > 1 && part.starts_with('0'))
            {
                return Err(InvalidFrameToken);
            }
            part.parse::<u64>().map_err(|_| InvalidFrameToken)
        };
        Ok(Self {
            boot_epoch: parse(epoch)?,
            seq: parse(seq)?,
        })
    }
}

impl TryFrom<String> for FrameToken {
    type Error = InvalidFrameToken;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<FrameToken> for String {
    fn from(value: FrameToken) -> Self {
        value.to_string()
    }
}

impl JsonSchema for FrameToken {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "FrameToken".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^frm_(0|[1-9][0-9]{0,19})_(0|[1-9][0-9]{0,19})$",
            "description": "Desktop generation and sequence as unsigned 64-bit decimal integers."
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("expected frame_{{boot_epoch}}_{{seq}} with unsigned 64-bit decimal components")]
pub struct InvalidFrameToken;
