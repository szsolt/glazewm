use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{BindingModeConfig, ContainerDto, TilingDirection, WmEvent};

pub const DEFAULT_IPC_PORT: u16 = 6123;

/// Environment variable that overrides the IPC server port.
pub const IPC_PORT_ENV_VAR: &str = "GLAZEWM_IPC_PORT";

/// Returns the port the IPC server listens on and clients connect to.
///
/// Reads `GLAZEWM_IPC_PORT` and falls back to `DEFAULT_IPC_PORT` when it
/// is unset or empty. Errors if it is set to anything but a port number.
pub fn ipc_port() -> anyhow::Result<u16> {
  parse_ipc_port(std::env::var(IPC_PORT_ENV_VAR).ok().as_deref())
}

/// Parses an IPC port override, falling back to `DEFAULT_IPC_PORT`.
fn parse_ipc_port(value: Option<&str>) -> anyhow::Result<u16> {
  match value.map(str::trim) {
    None | Some("") => Ok(DEFAULT_IPC_PORT),
    Some(value) => match value.parse::<u16>() {
      Ok(port) if port != 0 => Ok(port),
      _ => anyhow::bail!(
        "Invalid {IPC_PORT_ENV_VAR} value '{value}'. Expected a port number between 1 and 65535."
      ),
    },
  }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "messageType", rename_all = "snake_case")]
pub enum ServerMessage {
  ClientResponse(ClientResponseMessage),
  EventSubscription(EventSubscriptionMessage),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientResponseMessage {
  pub client_message: String,
  pub data: Option<ClientResponseData>,
  pub error: Option<String>,
  pub success: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ClientResponseData {
  AppMetadata(AppMetadataData),
  BindingModes(BindingModesData),
  Command(CommandData),
  EventSubscribe(EventSubscribeData),
  EventUnsubscribe,
  Focused(FocusedData),
  Monitors(MonitorsData),
  TilingDirection(TilingDirectionData),
  Windows(WindowsData),
  Workspaces(WorkspacesData),
  Paused(bool),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppMetadataData {
  pub version: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BindingModesData {
  pub binding_modes: Vec<BindingModeConfig>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandData {
  pub subject_container_id: Uuid,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventSubscribeData {
  pub subscription_id: Uuid,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FocusedData {
  pub focused: ContainerDto,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorsData {
  pub monitors: Vec<ContainerDto>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TilingDirectionData {
  pub tiling_direction: TilingDirection,
  pub direction_container: ContainerDto,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowsData {
  pub windows: Vec<ContainerDto>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspacesData {
  pub workspaces: Vec<ContainerDto>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventSubscriptionMessage {
  pub data: Option<WmEvent>,
  pub error: Option<String>,
  pub subscription_id: Uuid,
  pub success: bool,
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn parse_ipc_port_values() {
    assert_eq!(parse_ipc_port(None).unwrap(), DEFAULT_IPC_PORT);
    assert_eq!(parse_ipc_port(Some(" ")).unwrap(), DEFAULT_IPC_PORT);
    assert_eq!(parse_ipc_port(Some("7123")).unwrap(), 7123);
    assert!(parse_ipc_port(Some("0")).is_err());
    assert!(parse_ipc_port(Some("70000")).is_err());
    assert!(parse_ipc_port(Some("abc")).is_err());
  }
}
