//! Emit an actual observe response and the action lists before wire serialization for the MCP test.
#[path = "../tests/common/mod.rs"]
mod common;

use common::{HarnessDriver, start_req};
use computah::{AxFlags, ComputerEngine, ObserveRequest};

fn main() -> Result<(), String> {
    let driver = HarnessDriver::new();
    {
        let mut tree = driver.tree.lock().map_err(|e| e.to_string())?;
        let mut panel = tree.nodes[1].clone();
        panel.role = "panel".into();
        panel.label.clear();
        panel.value = None;
        panel.value_total_chars = None;
        panel.flags = AxFlags { enabled: true, ..Default::default() };
        panel.id = 5;
        tree.nodes.push(panel.clone());
        panel.id = 6;
        panel.bounds = None;
        tree.nodes.push(panel.clone());
        panel.id = 7;
        panel.role = "AXButton".into();
        panel.secondary_actions.push("AXShowMenu".into());
        tree.nodes.push(panel.clone());
        panel.id = 8;
        panel.flags.enabled = false;
        tree.nodes.push(panel);
        tree.nodes[0].children.extend(5..=8);
    }
    let engine = ComputerEngine::new(driver);
    let lease = engine.start(&start_req("wire", "com.example.notes", Some(42), "fp")).map_err(|e| e.message)?;
    let view = engine.observe(&ObserveRequest { lease_id: lease.lease_id, ..Default::default() }).map_err(|e| e.message)?;
    let actions: Vec<_> = view.elements.iter().map(|e| (&e.verbs, &e.secondary_actions)).collect();
    serde_json::to_writer(std::io::stdout(), &(actions, &view)).map_err(|e| e.to_string())
}
