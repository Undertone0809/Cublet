//! MCP adapter. Each connection owns its discovery cache, plans and receipts.
use serde_json::Value;
use std::path::Path;

#[cfg(target_os = "macos")]
pub(crate) use crate::application_service::ApplicationSession;

#[cfg(target_os = "macos")]
impl ApplicationSession {
    pub(crate) fn call(
        &mut self,
        method: &str,
        args: Value,
        before_remove: impl FnOnce(Vec<&Path>) -> Result<(), String>,
    ) -> Result<Value, String> {
        match method {
            "search_applications" => self.search(
                args["query"].as_str().unwrap_or(""),
                args["refresh"] == true,
                args["offset"].as_u64().unwrap_or(0) as usize,
                args["limit"].as_u64().unwrap_or(50) as usize,
            ),
            "preview_app_uninstall" => self.preview(
                serde_json::from_value(args["paths"].clone()).map_err(|_| "Invalid paths")?,
                args["retryPlanId"].as_str(),
            ),
            "execute_app_uninstall" => self.execute_with_barrier(
                args["planId"].as_str().ok_or("Invalid planId")?,
                serde_json::from_value(args["selectedIds"].clone())
                    .map_err(|_| "Invalid selection")?,
                serde_json::from_value(args["mode"].clone()).map_err(|_| "Invalid mode")?,
                args["confirmed"] == true,
                before_remove,
            ),
            _ => Err("Unsupported application operation".into()),
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) struct ApplicationSession;

#[cfg(not(target_os = "macos"))]
impl ApplicationSession {
    pub(crate) fn launch() -> Result<Self, String> {
        Err("Applications are available on macOS".into())
    }
    pub(crate) fn call(
        &mut self,
        _: &str,
        _: Value,
        _: impl FnOnce(Vec<&Path>) -> Result<(), String>,
    ) -> Result<Value, String> {
        Err("Applications are available on macOS".into())
    }
}
