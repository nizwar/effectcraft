//! File ▸ Export ▸ WVAP… through the command registry.

use std::sync::Arc;

use serde_json::json;

use crate::Session;
use crate::config::MemoryConfig;

const KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

fn tmp(name: &str) -> String {
    let d = std::env::temp_dir().join(format!("effectcraft-wvap-tests-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d.join(name).to_string_lossy().to_string()
}

fn session() -> Session {
    let mut s = Session { config: Some(Arc::new(MemoryConfig::default())), ..Default::default() };
    s.execute("comp.new", json!({"name": "Gift", "width": 96, "height": 64, "frameRate": 30, "duration": 2})).unwrap();
    s.execute("layer.newSolid", json!({"color": "#ff8000", "width": 40, "height": 30})).unwrap();
    s.execute("prop.addKey", json!({"layer": "#1", "path": "transform/position", "time": 0.0, "value": [20.0, 32.0]})).unwrap();
    s.execute("prop.addKey", json!({"layer": "#1", "path": "transform/position", "time": 1.9, "value": [76.0, 32.0]})).unwrap();
    s
}

fn key_bytes(hex: &str) -> [u8; 32] {
    let mut k = [0u8; 32];
    for (i, b) in k.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
    }
    k
}

#[test]
fn exports_with_the_official_wanim_key_or_a_custom_one() {
    let mut s = session();
    let path = tmp("nokey.wvap");
    let e = s.execute_checked("file.exportWvap", json!({"path": path, "encoder": "builtin"})).unwrap_err().to_string();
    assert!(e.contains("file.setWanimKey"), "{e}");
    s.execute_checked("file.setWanimKey", json!({"key": KEY})).unwrap();
    let r = s.execute_checked("file.exportWvap", json!({"path": path, "encoder": "builtin", "quality": "small"})).unwrap();
    assert_eq!((&r["encoder"], &r["frames"], &r["customKey"], &r["alpha"]), (&json!("builtin"), &json!(60), &json!(false), &json!(true)), "{r}");
    assert_eq!(r["animations"], json!([{"key": "main", "frameCount": 60, "loop": true, "next": null}]));
    assert!(r["bytes"].as_u64().unwrap() > r["videoBytes"].as_u64().unwrap());
    assert!(r["level"].as_str().is_some() && r["averageKbps"].as_u64().is_some() && r["peakKbps"].as_u64().is_some());
    let bytes = std::fs::read(&path).unwrap();
    let f = effectcraft_wvap::open(&bytes, &key_bytes(KEY)).unwrap();
    assert!(!f.header.custom_key);
    assert_eq!(f.manifest["compositionId"], "Gift");
    let custom = "ff".repeat(32);
    let r = s.execute_checked("file.exportWvap", json!({"path": path, "encoder": "builtin", "key": custom, "everyNthFrame": 2, "scale": 0.5})).unwrap();
    assert_eq!((&r["frames"], &r["fps"], &r["customKey"]), (&json!(30), &json!(15.0), &json!(true)));
    let bytes = std::fs::read(&path).unwrap();
    assert!(effectcraft_wvap::read_header(&bytes).unwrap().custom_key);
    assert!(effectcraft_wvap::open(&bytes, &key_bytes(&custom)).is_ok());
}

#[test]
fn comp_markers_give_animations_and_events_and_named_layers_slots() {
    let mut s = session();
    s.execute_checked("file.setWanimKey", json!({"key": KEY})).unwrap();
    s.execute_checked("markers.set", json!({"new": true, "time": 0.0, "duration": 0.5, "comment": "intro next=idle"})).unwrap();
    s.execute_checked("markers.set", json!({"new": true, "time": 0.5, "duration": 1.5, "comment": "idle loop"})).unwrap();
    s.execute_checked("markers.set", json!({"new": true, "time": 0.4, "comment": "event:impact"})).unwrap();
    s.execute_checked("layer.newSolid", json!({"color": "#808080", "width": 24, "height": 24})).unwrap();
    s.execute_checked("layer.rename", json!({"layer": "#1", "name": "{{avatar}}"})).unwrap();
    let path = tmp("markers.wvap");
    let r = s.execute_checked("file.exportWvap", json!({"path": path, "encoder": "builtin", "animations": "markers"})).unwrap();
    assert_eq!(
        r["animations"],
        json!([{"key": "intro", "frameCount": 15, "loop": false, "next": "idle"}, {"key": "idle", "frameCount": 45, "loop": true, "next": null}])
    );
    assert_eq!(r["events"], json!([{"frame": 12, "name": "impact"}]));
    assert_eq!(r["slots"], json!(["avatar"]));
    let f = effectcraft_wvap::open(&std::fs::read(&path).unwrap(), &key_bytes(KEY)).unwrap();
    assert_eq!(f.manifest["slots"][0]["mask"], json!(null), "a plain box");
    assert_eq!(f.manifest["slotTracks"][0]["frames"].as_array().unwrap().len(), 60);
    // A marker comment that is no key says which marker it is.
    s.execute_checked("markers.set", json!({"new": true, "time": 1.0, "duration": 0.2, "comment": "fade out slowly"})).unwrap();
    let e = s.execute_checked("file.exportWvap", json!({"path": path, "animations": "markers"})).unwrap_err().to_string();
    assert!(e.contains("1.000 s") && e.contains("fade out slowly") && e.contains("next=<key>"), "{e}");
}

#[test]
fn bad_parameters_are_errors() {
    let mut s = session();
    s.execute_checked("file.setWanimKey", json!({"key": KEY})).unwrap();
    let path = tmp("bad.wvap");
    for (p, msg) in [
        (json!({"scale": 2.5}), "`scale`"),
        (json!({"alphaScale": 0.7}), "`alphaScale`"),
        (json!({"quality": "best"}), "`quality`"),
        (json!({"encoder": "ffmpeg"}), "`encoder`"),
        (json!({"crf": 60}), "`crf`"),
        (json!({"animations": "chapters"}), "or \"markers\""),
        (json!({"animations": [{"key": "a", "firstFrame": 0, "lastFrame": 9, "then": "b"}]}), "unknown field `then`"),
        (json!({"animations": [{"key": "a", "firstFrame": 0, "lastFrame": 9, "next": "b"}]}), "does not exist"),
        (json!({"events": [{"frame": 99, "name": "x"}]}), "outside every animation"),
        (json!({"workArea": true, "animations": [{"key": "a", "firstFrame": 0, "lastFrame": 9}]}), "pass one of them"),
        (json!({"encoder": "x265", "x265": "/nonexistent/x265"}), "x265 was not found"),
    ] {
        let mut params = p.clone();
        params["path"] = json!(path);
        let e = s.execute_checked("file.exportWvap", params).unwrap_err().to_string();
        assert!(e.contains(msg), "{p}: {e}");
    }
}

#[test]
fn wvap_menu_entry_exists() {
    let entries = crate::menus::entries();
    let find = |cmd: &str| entries.iter().find(|(_, e)| e.command == cmd).map(|(p, e)| (p.join(" > "), e.label.clone()));
    assert_eq!(find("file.exportWvap"), Some(("File > Export".into(), "WVAP...".into())));
}
