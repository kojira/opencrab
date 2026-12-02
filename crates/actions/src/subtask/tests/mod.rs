use super::*;
use std::collections::HashSet;
use std::sync::Mutex;

use opencrab_core::{
    ActionExecutor, ActionResult, DispatchOutcome, FunctionDefinition, ToolCall, ToolDispatcher,
};

include!("sink.rs");
include!("dispatcher.rs");
include!("manage.rs");
include!("lifecycle.rs");
include!("batch.rs");
include!("classification.rs");
