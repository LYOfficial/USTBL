//! The platform calls publishing makes and the account and instance they act
//! for.

use crate::account::helpers::vustb;
use crate::account::models::AccountInfo;
use crate::error::{USTBLError, USTBLResult};
use crate::instance::models::misc::{Instance, InstanceError};
use crate::instance::modpack_update::sources::{campus_client, CAMPUS_API};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;
use tauri::{AppHandle, Manager};

pub(super) fn can_publish_modpacks(user_group: &str, modpack_publish_enabled: bool) -> bool {
  modpack_publish_enabled
    || matches!(
      user_group,
      "super_admin" | "admin" | "platform_manager" | "server_manager"
    )
}

/// The UI hides publishing from other accounts, but the permission is checked
/// here too; the platform authenticates the bearer token again.
pub(super) fn ensure_manager(app: &AppHandle) -> USTBLResult<()> {
  let binding = app.state::<Mutex<AccountInfo>>();
  let account_state = binding.lock()?;
  let account = account_state
    .vustb_account
    .as_ref()
    .ok_or_else(|| USTBLError("请先登录像素北科账号".to_string()))?;
  if can_publish_modpacks(&account.user_group, account.modpack_publish_enabled) {
    Ok(())
  } else {
    Err(USTBLError("当前像素北科账号没有整合包发布权限".to_string()))
  }
}

/// Deleting a whole modpack is for administrators; the platform checks again.
pub(super) fn ensure_admin(app: &AppHandle) -> USTBLResult<()> {
  let binding = app.state::<Mutex<AccountInfo>>();
  let account_state = binding.lock()?;
  let user_group = account_state
    .vustb_account
    .as_ref()
    .map(|account| account.user_group.as_str())
    .ok_or_else(|| USTBLError("请先登录像素北科账号".to_string()))?;
  if matches!(user_group, "super_admin" | "admin") {
    Ok(())
  } else {
    Err(USTBLError("只有管理员可以删除校内整合包".to_string()))
  }
}

/// The server explains refusals in `detail`; pass that on instead of a bare
/// status code. Conflicts also carry a machine readable `code`, and some
/// (such as `UPLOAD_RESTARTED`) carry further fields next to `code`/`message`.
pub(super) async fn failure_detail(response: reqwest::Response) -> (Option<Value>, USTBLError) {
  let status = response.status();
  let body = response.json::<Value>().await.ok();
  let detail = body.and_then(|body| body.get("detail").cloned());
  let message = match &detail {
    Some(Value::String(text)) => Some(text.clone()),
    Some(other) => other
      .get("message")
      .and_then(Value::as_str)
      .map(str::to_string),
    None => None,
  };
  (
    detail,
    USTBLError(message.unwrap_or_else(|| format!("HTTP {status}"))),
  )
}

pub(super) async fn failure_code(response: reqwest::Response) -> (Option<String>, USTBLError) {
  let (detail, error) = failure_detail(response).await;
  let code = detail
    .as_ref()
    .and_then(|detail| detail.get("code"))
    .and_then(Value::as_str)
    .map(str::to_string);
  (code, error)
}

pub(super) async fn failure(response: reqwest::Response) -> USTBLError {
  failure_code(response).await.1
}

pub(super) async fn authed_json(
  app: &AppHandle,
  method: reqwest::Method,
  path: &str,
  body: Option<Value>,
) -> USTBLResult<reqwest::Response> {
  let url = format!("{CAMPUS_API}{path}");
  let client = campus_client(app);
  vustb::send_authenticated_with(app, &client, |client, token| {
    let request = client.request(method.clone(), &url).bearer_auth(token);
    match &body {
      Some(body) => request.json(body),
      None => request,
    }
  })
  .await
}

pub(super) fn instance_of(app: &AppHandle, instance_id: &str) -> USTBLResult<Instance> {
  let binding = app.state::<Mutex<HashMap<String, Instance>>>();
  let state = binding.lock()?;
  Ok(
    state
      .get(instance_id)
      .ok_or(InstanceError::InstanceNotFoundByID)?
      .clone(),
  )
}
