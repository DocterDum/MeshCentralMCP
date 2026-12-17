//! One or more MeshCentral servers behind a single MCP server.
//!
//! Devices are addressed by their MeshCentral id alone, so the agent never has to
//! pick a server first: an index from device id to server is filled whenever
//! devices are listed, and refreshed once on a miss. Ids are derived from each
//! agent's certificate, so they don't collide across servers. An id may carry a
//! server prefix (`acme:node//...`) to force one. With a single server there is
//! no lookup at all.
//!
//! Settings: one server is `MESH_SERVER_URL`, `MESH_TOKEN_USER`, `MESH_TOKEN_PASS`.
//! Several are `MESH_INSTANCES=acme,home` plus `MESH_ACME_SERVER_URL`,
//! `MESH_ACME_TOKEN_USER`, `MESH_ACME_TOKEN_PASS` and so on.

use crate::mesh::{Credentials, Group, Mesh, Node};
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub struct Instance {
    pub name: String,
    pub mesh: Arc<Mesh>,
}

pub struct Fleet {
    pub instances: Vec<Instance>,
    /// Device id -> index into `instances`.
    index: Mutex<HashMap<String, usize>>,
}

/// One server's listing, or why it failed.
pub type Listing = (usize, Result<(Vec<Group>, Vec<Node>)>);

fn var(name: &str) -> Result<String> {
    std::env::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .with_context(|| {
            format!("{name} is not set (run `meshcentral-mcp init`, or see .env.example)")
        })
}

impl Fleet {
    pub fn from_env() -> Result<Self> {
        let mut instances = Vec::new();
        match std::env::var("MESH_INSTANCES")
            .ok()
            .filter(|v| !v.trim().is_empty())
        {
            None => instances.push(Instance {
                name: "default".into(),
                mesh: Arc::new(Mesh::new(
                    var("MESH_SERVER_URL")?,
                    Credentials {
                        user: var("MESH_TOKEN_USER")?,
                        pass: var("MESH_TOKEN_PASS")?,
                    },
                )),
            }),
            Some(list) => {
                for name in list.split(',').map(str::trim).filter(|n| !n.is_empty()) {
                    if name.contains(':') {
                        bail!("instance name '{name}' can't contain ':'");
                    }
                    if instances
                        .iter()
                        .any(|i: &Instance| i.name.eq_ignore_ascii_case(name))
                    {
                        bail!("instance '{name}' is listed twice in MESH_INSTANCES");
                    }
                    let key: String = name
                        .to_ascii_uppercase()
                        .chars()
                        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                        .collect();
                    instances.push(Instance {
                        name: name.to_string(),
                        mesh: Arc::new(Mesh::new(
                            var(&format!("MESH_{key}_SERVER_URL"))?,
                            Credentials {
                                user: var(&format!("MESH_{key}_TOKEN_USER"))?,
                                pass: var(&format!("MESH_{key}_TOKEN_PASS"))?,
                            },
                        )),
                    });
                }
                if instances.is_empty() {
                    bail!("MESH_INSTANCES is set but names no instances");
                }
            }
        }
        Ok(Fleet {
            instances,
            index: Mutex::new(HashMap::new()),
        })
    }

    pub fn multi(&self) -> bool {
        self.instances.len() > 1
    }

    fn find(&self, name: &str) -> Option<usize> {
        self.instances
            .iter()
            .position(|i| i.name.eq_ignore_ascii_case(name))
    }

    /// List devices on every server (or just `only`) at once, updating the index.
    pub async fn inventory(&self, only: Option<&str>) -> Result<Vec<Listing>> {
        let picked: Vec<usize> = match only {
            Some(name) => vec![self.find(name).with_context(|| {
                format!(
                    "no instance named '{name}' (have: {})",
                    self.instances
                        .iter()
                        .map(|i| i.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?],
            None => (0..self.instances.len()).collect(),
        };
        let results = futures_util::future::join_all(
            picked
                .iter()
                .map(|&i| async move { (i, self.instances[i].mesh.inventory().await) }),
        )
        .await;
        let mut index = self.index.lock().unwrap();
        for (i, r) in &results {
            if let Ok((_, nodes)) = r {
                for n in nodes {
                    index.insert(n.id.clone(), *i);
                }
            }
        }
        Ok(results)
    }

    /// The server a device is on, and its bare node id.
    pub async fn resolve(&self, device: &str) -> Result<(usize, String)> {
        let device = device.trim();
        if let Some((prefix, rest)) = device.split_once(':')
            && rest.starts_with("node/")
            && let Some(i) = self.find(prefix)
        {
            return Ok((i, rest.to_string()));
        }
        if !self.multi() {
            return Ok((0, device.to_string()));
        }
        if let Some(&i) = self.index.lock().unwrap().get(device) {
            return Ok((i, device.to_string()));
        }
        self.inventory(None).await?;
        match self.index.lock().unwrap().get(device) {
            Some(&i) => Ok((i, device.to_string())),
            None => bail!(
                "no device with id '{device}' on any MeshCentral server (see mesh_list_devices)"
            ),
        }
    }

    pub fn mesh(&self, i: usize) -> Arc<Mesh> {
        self.instances[i].mesh.clone()
    }

    /// Command ids are per server; with several servers they carry the server's name.
    pub fn command_id(&self, i: usize, rid: &str) -> String {
        if self.multi() {
            format!("{}:{rid}", self.instances[i].name)
        } else {
            rid.to_string()
        }
    }

    /// Undo `command_id`.
    pub fn split_command_id(&self, id: &str) -> Result<(usize, String)> {
        if !self.multi() {
            return Ok((0, id.to_string()));
        }
        let (name, rid) = id
            .split_once(':')
            .with_context(|| format!("'{id}' is not a command id from mesh_run_command"))?;
        let i = self
            .find(name)
            .with_context(|| format!("no instance named '{name}'"))?;
        Ok((i, rid.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fleet(names: &[&str]) -> Fleet {
        Fleet {
            instances: names
                .iter()
                .map(|n| Instance {
                    name: n.to_string(),
                    mesh: Arc::new(Mesh::new(
                        "https://mesh.example.com".into(),
                        Credentials {
                            user: "u".into(),
                            pass: "p".into(),
                        },
                    )),
                })
                .collect(),
            index: Mutex::new(HashMap::new()),
        }
    }

    #[tokio::test]
    async fn a_single_server_needs_no_lookup() {
        let f = fleet(&["default"]);
        assert_eq!(
            f.resolve("node//abc").await.unwrap(),
            (0, "node//abc".into())
        );
    }

    #[tokio::test]
    async fn a_prefix_picks_the_server() {
        let f = fleet(&["acme", "home"]);
        assert_eq!(
            f.resolve("HOME:node//abc").await.unwrap(),
            (1, "node//abc".into())
        );
    }

    #[tokio::test]
    async fn indexed_ids_route_without_a_prefix() {
        let f = fleet(&["acme", "home"]);
        f.index.lock().unwrap().insert("node//abc".into(), 1);
        assert_eq!(
            f.resolve("node//abc").await.unwrap(),
            (1, "node//abc".into())
        );
    }

    #[test]
    fn command_ids_carry_the_server_only_when_there_are_several() {
        let one = fleet(&["default"]);
        assert_eq!(one.command_id(0, "run2"), "run2");
        assert_eq!(one.split_command_id("run2").unwrap(), (0, "run2".into()));
        let two = fleet(&["acme", "home"]);
        assert_eq!(two.command_id(1, "run2"), "home:run2");
        assert_eq!(
            two.split_command_id("home:run2").unwrap(),
            (1, "run2".into())
        );
        assert!(two.split_command_id("run2").is_err());
    }
}
