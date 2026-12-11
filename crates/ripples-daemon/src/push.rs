use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use futures_channel::oneshot;
use soup::prelude::*;
use zeroize::Zeroizing;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushEvent {
    Connected,
    /// Ids of the changed files when the server knows them.
    FilesChanged(Option<Vec<String>>),
    /// The notifications app has something new.
    Notification,
    Disconnected(String),
}

/// notify_push client; reconnects with backoff until dropped.
pub struct Push {
    stop: Rc<Cell<bool>>,
    ws: Rc<RefCell<Option<soup::WebsocketConnection>>>,
    wake: Rc<RefCell<Option<oneshot::Sender<()>>>>,
}

impl Drop for Push {
    fn drop(&mut self) {
        self.stop.set(true);
        if let Some(ws) = self.ws.borrow_mut().take() {
            ws.close(1000, None);
        }
        if let Some(w) = self.wake.borrow_mut().take() {
            let _ = w.send(());
        }
    }
}

impl Push {
    pub fn start(url: String, login: String, password: Zeroizing<String>, on_event: impl Fn(PushEvent) + 'static) -> Push {
        let stop = Rc::new(Cell::new(false));
        let ws_slot: Rc<RefCell<Option<soup::WebsocketConnection>>> = Rc::default();
        let wake: Rc<RefCell<Option<oneshot::Sender<()>>>> = Rc::default();
        let (st, slot, wk) = (stop.clone(), ws_slot.clone(), wake.clone());
        let on_event: Rc<dyn Fn(PushEvent)> = Rc::new(on_event);
        glib::spawn_future_local(async move {
            let session = soup::Session::new();
            let mut backoff = 2u64;
            while !st.get() {
                let msg = soup::Message::new("GET", &url).expect("websocket URL from server capabilities");
                match session.websocket_connect_async_future(&msg, None, &[], glib::Priority::DEFAULT).await {
                    Ok(ws) => {
                        ws.set_keepalive_interval(120);
                        let (closed_tx, closed_rx) = oneshot::channel::<String>();
                        let closed_tx = Rc::new(RefCell::new(Some(closed_tx)));
                        let authed = Rc::new(Cell::new(false));
                        {
                            let closed_tx = closed_tx.clone();
                            let authed = authed.clone();
                            let on = on_event.clone();
                            ws.connect_message(move |ws, _, bytes| {
                                let text = String::from_utf8_lossy(bytes);
                                let text = text.trim();
                                if text == "authenticated" {
                                    authed.set(true);
                                    ws.send_text("listen notify_file_id");
                                    (on)(PushEvent::Connected);
                                } else if text.starts_with("err:") {
                                    if let Some(t) = closed_tx.borrow_mut().take() {
                                        let _ = t.send(text.to_string());
                                    }
                                    ws.close(1000, None);
                                } else if let Some(rest) = text.strip_prefix("notify_file_id") {
                                    (on)(PushEvent::FilesChanged(parse_ids(rest)));
                                } else if text == "notify_file" || text.starts_with("notify_file ") {
                                    (on)(PushEvent::FilesChanged(None));
                                } else if text == "notify_notification" {
                                    (on)(PushEvent::Notification);
                                }
                            });
                        }
                        {
                            let closed_tx = closed_tx.clone();
                            ws.connect_closed(move |ws| {
                                if let Some(t) = closed_tx.borrow_mut().take() {
                                    let _ = t.send(format!("closed ({})", ws.close_code()));
                                }
                            });
                        }
                        ws.send_text(&login);
                        ws.send_text(&password);
                        *slot.borrow_mut() = Some(ws);
                        let why = closed_rx.await.unwrap_or_else(|_| "closed".into());
                        slot.borrow_mut().take();
                        if authed.get() {
                            backoff = 2;
                        }
                        if st.get() {
                            break;
                        }
                        on_event(PushEvent::Disconnected(why));
                    }
                    Err(e) => on_event(PushEvent::Disconnected(e.to_string())),
                }
                let (tx, rx) = oneshot::channel();
                *wk.borrow_mut() = Some(tx);
                let delay = glib::timeout_future(Duration::from_secs(backoff));
                futures_util::future::select(Box::pin(delay), rx).await;
                backoff = (backoff * 2).min(300);
            }
        });
        Push { stop, ws: ws_slot, wake }
    }

    /// Skips the backoff wait, e.g. after the network comes back.
    pub fn reconnect_now(&self) {
        if let Some(w) = self.wake.borrow_mut().take() {
            let _ = w.send(());
        }
    }
}

fn parse_ids(json: &str) -> Option<Vec<String>> {
    let v: serde_json::Value = serde_json::from_str(json.trim()).ok()?;
    v.as_array()?.iter().map(|x| x.as_u64().map(|n| n.to_string()).or_else(|| x.as_str().map(str::to_string))).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn file_ids() {
        assert_eq!(super::parse_ids(" [12, 345]"), Some(vec!["12".into(), "345".into()]));
        assert_eq!(super::parse_ids(r#"["7"]"#), Some(vec!["7".into()]));
        assert_eq!(super::parse_ids("garbage"), None);
    }
}
