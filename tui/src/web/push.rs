// web/push.rs — `/api/v2/push`: the devices that get notifications (push/).
// An answer never holds a subscription: whoever has one can send to it.

use serde_json::{json, Value};

use super::{Req, Resp};
use crate::db::Db;
use crate::push::crypto::Vapid;
use crate::push::{self, send, Device};
use crate::session::unix_now;

const MAX_DEVICES: usize = 20;
const MAX_NAME: usize = 60;

type Answer = Result<Value, Resp>;

/// `parts`: the decoded path after /api/v2/push/.
pub fn route(req: &Req, parts: &[&str]) -> Resp {
    let answer = Db::open_default()
        .map_err(failed)
        .and_then(|db| handle(&db, req, parts));
    answer.map_or_else(|refused| refused, |v| Resp::json(&v))
}

fn handle(db: &Db, req: &Req, parts: &[&str]) -> Answer {
    match (req.method.as_str(), parts) {
        ("GET", []) => {
            let key = Vapid::load().map_err(failed)?.public();
            list(db, &key, req.query.get("id").map(String::as_str))
        }
        ("POST", ["devices"]) => add(db, posted(req)?),
        ("PUT", ["devices", id]) => renew(db, id, posted(req)?),
        ("DELETE", ["devices", id]) => {
            db.remove_push_device(id).map_err(failed)?;
            Ok(json!({ "ok": true }))
        }
        ("POST", ["devices", id, "test"]) => test(db, id),
        _ => Err(Resp::err(404, "not found")),
    }
}

fn failed(why: impl ToString) -> Resp {
    Resp::err(500, &why.to_string())
}

fn removed() -> Resp {
    Resp::err(404, "This device was removed.")
}

/// `me`: the id that the browser which asks has. `renew` tells it that its
/// subscription has expired, which it cannot see itself.
fn list(db: &Db, key: &str, me: Option<&str>) -> Answer {
    let all = db.push_devices().map_err(failed)?;
    let renew = all.iter().any(|d| Some(&*d.id) == me && !d.active());
    let devices: Vec<Value> = all
        .iter()
        .filter(|d| d.active())
        .map(|d| {
            json!({
                "id": d.id,
                "name": d.name,
                "created_at": d.created_at,
                "sent_at": d.sent_at,
                "error": d.error,
            })
        })
        .collect();
    Ok(json!({ "key": key, "devices": devices, "renew": renew }))
}

/// The name and subscription a browser sent, checked; without an id.
fn posted(req: &Req) -> Result<Device, Resp> {
    let v = req.json()?;
    let text = |path: &str| v.pointer(path).and_then(Value::as_str).unwrap_or("");
    let name: String = text("/name").chars().filter(|c| !c.is_control()).collect();
    let name: String = name.trim().chars().take(MAX_NAME).collect();
    let device = Device {
        name: if name.is_empty() {
            "Browser".into()
        } else {
            name
        },
        endpoint: text("/subscription/endpoint").into(),
        p256dh: text("/subscription/keys/p256dh").into(),
        auth: text("/subscription/keys/auth").into(),
        created_at: unix_now(),
        ..Default::default()
    };
    let bad = |why: String| Resp::err(400, &why);
    send::check_endpoint(&device.endpoint).map_err(bad)?;
    send::check_keys(&device.p256dh, &device.auth).map_err(bad)?;
    Ok(device)
}

fn add(db: &Db, mut device: Device) -> Answer {
    let all = db.push_devices().map_err(failed)?;
    let active = all.iter().filter(|d| d.active()).count();
    if let Some(known) = all.iter().find(|d| d.endpoint == device.endpoint) {
        device.id = known.id.clone();
        db.renew_push_device(&device).map_err(failed)?;
    } else if active >= MAX_DEVICES {
        let why = format!("There are {active} devices already. Remove one first.");
        return Err(Resp::err(409, &why));
    } else {
        first(db, active)?;
        device.id = uuid::Uuid::new_v4().to_string();
        db.add_push_device(&device).map_err(failed)?;
    }
    Ok(json!({ "id": device.id }))
}

fn renew(db: &Db, id: &str, mut device: Device) -> Answer {
    let all = db.push_devices().map_err(failed)?;
    if !all.iter().any(|d| d.id == id) {
        return Err(removed());
    }
    first(db, all.iter().filter(|d| d.active()).count())?;
    device.id = id.into();
    if !db.renew_push_device(&device).map_err(failed)? {
        return Err(removed());
    }
    Ok(json!({ "ok": true }))
}

/// Before a device is added to `active` others: with none, what waits now is
/// old. The device comes after it, so no pass can send that in between.
fn first(db: &Db, active: usize) -> Result<(), Resp> {
    if active == 0 {
        push::baseline(db).map_err(failed)?;
    }
    Ok(())
}

fn test(db: &Db, id: &str) -> Answer {
    let all = db.push_devices().map_err(failed)?;
    let device = all.iter().find(|d| d.id == id && d.active());
    let device = device.ok_or_else(removed)?;
    // Not the app's name as the title: iOS adds "from <app>" by itself.
    let payload = json!({
        "title": "Notifications work on this device",
        "body": "This is a test.",
        "tag": "test",
        "href": "#/settings",
    });
    let message = send::Message {
        payload: payload.to_string().into_bytes(),
        topic: "test".into(),
    };
    send::deliver_now(db, device, message).map_err(|why| Resp::err(502, &why))?;
    Ok(json!({ "ok": true }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::push::crypto::tests::browser_keys;

    fn ask(db: &Db, method: &str, path: &str, body: Value) -> Result<Value, (u16, String)> {
        let (path, query) = path.split_once("?id=").unwrap_or((path, ""));
        let req = Req {
            method: method.into(),
            path: String::new(),
            query: [("id".to_string(), query.to_string())].into(),
            headers: Default::default(),
            body: body.to_string().into_bytes(),
            peer: "127.0.0.1".parse().unwrap(),
        };
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        handle(db, &req, &parts).map_err(|r| (r.status, String::from_utf8(r.body).unwrap()))
    }

    fn listed(db: &Db, me: Option<&str>) -> Value {
        list(db, "KEY", me).ok().unwrap()
    }

    fn subscription(name: &str, endpoint: &str) -> Value {
        let (p256dh, auth) = browser_keys();
        json!({"name": name, "subscription":
            {"endpoint": endpoint, "keys": {"p256dh": p256dh, "auth": auth}}})
    }

    fn apple(n: usize) -> String {
        format!("https://web.push.apple.com/secret{n}")
    }

    #[test]
    fn a_device_comes_and_goes() {
        let db = Db::open_in_memory().unwrap();
        let sub = subscription("  iPhone\n ", &apple(1));
        let id = ask(&db, "POST", "devices", sub.clone()).unwrap()["id"].clone();
        let id = id.as_str().unwrap();
        let again = ask(&db, "POST", "devices", sub.clone()).unwrap();
        assert_eq!(again["id"], id, "the same subscription is the same device");
        let v = listed(&db, Some(id));
        assert_eq!((&v["key"], &v["renew"]), (&json!("KEY"), &json!(false)));
        assert_eq!(v["devices"].as_array().unwrap().len(), 1);
        assert_eq!(v["devices"][0]["name"], "iPhone");
        let keys = &sub["subscription"]["keys"];
        for secret in ["push.apple", "secret1", keys["p256dh"].as_str().unwrap()] {
            assert!(!v.to_string().contains(secret), "{v}");
        }
        assert!(v["devices"][0].get("auth").is_none());

        db.expire_push_device(id, &apple(1), 5).unwrap();
        let v = listed(&db, Some(id));
        assert_eq!((&v["devices"], &v["renew"]), (&json!([]), &json!(true)));
        assert_eq!(listed(&db, Some("x"))["renew"], false);
        let gone = ask(&db, "POST", &format!("devices/{id}/test"), json!({}));
        assert_eq!(gone.unwrap_err().0, 404);
        let path = format!("devices/{id}");
        ask(&db, "PUT", &path, subscription("", &apple(2))).unwrap();
        let v = listed(&db, Some(id));
        assert_eq!(
            (&v["devices"][0]["name"], &v["renew"]),
            (&json!("Browser"), &json!(false))
        );

        ask(&db, "DELETE", &path, json!({})).unwrap();
        let e = ask(&db, "PUT", &path, subscription("", &apple(2))).unwrap_err();
        assert_eq!(e.0, 404, "one that was removed elsewhere stays removed");
        assert_eq!(ask(&db, "GET", "nothing", json!({})).unwrap_err().0, 404);
    }

    #[test]
    fn a_bad_subscription_is_refused() {
        let db = Db::open_in_memory().unwrap();
        let mut no_keys = subscription("x", &apple(1));
        no_keys["subscription"]["keys"] = json!({});
        for bad in [
            subscription("x", "https://127.0.0.1/"),
            no_keys,
            json!({}),
            json!([]),
        ] {
            let e = ask(&db, "POST", "devices", bad).unwrap_err();
            assert_eq!(e.0, 400, "{e:?}");
            assert!(e.1.contains("not "), "{e:?}");
        }
        assert!(db.push_devices().unwrap().is_empty());
    }

    #[test]
    fn at_most_twenty_devices() {
        let db = Db::open_in_memory().unwrap();
        for n in 0..MAX_DEVICES {
            ask(&db, "POST", "devices", subscription("x", &apple(n))).unwrap();
        }
        let e = ask(&db, "POST", "devices", subscription("x", &apple(99))).unwrap_err();
        assert_eq!(e.0, 409);
        ask(&db, "POST", "devices", subscription("x", &apple(3))).unwrap();
    }
}
