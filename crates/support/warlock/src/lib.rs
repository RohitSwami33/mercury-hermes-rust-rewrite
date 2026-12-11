//! Warlock's linked repository tools and their Mercury model definitions.

mod mcp;

pub use mcp::{Approval, ManagedServer};
use serde_json::{Value, json};

pub use warlock_operations::{
    Configuration, PreparedCall, Workspace, bounded_result, help, skills,
};

pub fn tool_specs() -> impl Iterator<Item = Value> {
    warlock_operations::catalog().iter().map(|operation| {
        json!({
            "type": "function",
            "function": {
                "name": operation.name,
                "description": operation.description,
                "parameters": operation.input_schema,
            },
        })
    })
}
