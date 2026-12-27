//! Browser runtime (`craft_ui::shell::app::start_web` + `web-sys` `fetch` + `craft-web-host` + `craft-web-api`).
use crate::state::{
    AppState, Incoming, Outgoing, RpcError, classify_http_status_error, decode_pair_reply, decode_reply,
    encode_pair_request, encode_request, verify_http_response_fingerprint,
};
use boxcraft_model::Machine;
use boxcraft_remote::{HOST_FINGERPRINT_HEADER, HostReport, MachineStatus, Operation, PairReply, ServerUrl};
use craft_behavior::placement::Defaults;
use craft_theme::ModeChoice;
use craft_ui::runtime::egui::style::EguiStyle;
use craft_ui::runtime::env::RootEnv;
use craft_ui::runtime::frame::FrameInput;
use craft_ui::shell::app::{AppSpec, ShellApp, start_web};
use craft_web_api::methods::Methods;
use craft_web_api::page::{PageApi, Request as PageRequest};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use wasm_bindgen::JsCast as _;
use wasm_bindgen_futures::JsFuture;

pub fn start() {
    eframe::WebLogger::init(log::LevelFilter::Warn).ok();
    wasm_bindgen_futures::spawn_local(async {
        let Some(window) = web_sys::window() else { return };
        let Some(document) = window.document() else { return };
        let Some(canvas) = document
            .get_element_by_id("boxcraft_canvas")
            .and_then(|el| el.dyn_into::<web_sys::HtmlCanvasElement>().ok())
        else {
            log::error!("boxcraft_canvas element missing");
            return;
        };

        let initial_server = default_server_url(&window);
        let inbox: Rc<RefCell<VecDeque<Incoming>>> = Rc::new(RefCell::new(VecDeque::new()));
        let status_snapshot: Rc<RefCell<Value>> =
            Rc::new(RefCell::new(json!({ "mode": "remote-web", "connected": false, "busy": false })));

        // Connect to a hosting page if embedded (?host=parent or data-host="page").
        if let Some(host) = craft_web_host::web::Host::connect("boxcraft", &canvas) {
            let _ = host.post_ready(env!("CARGO_PKG_VERSION"), false);
        }

        // Expose read-only `window.boxcraft` status inspection via craft-web-api.
        let snapshot_for_api = status_snapshot.clone();
        let request: PageRequest = Rc::new(move |method: String, _params: Value| {
            let snapshot = snapshot_for_api.borrow().clone();
            Box::pin(async move {
                match method.as_str() {
                    "status" | "ui.inspect" => json!({ "ok": true, "result": snapshot }),
                    _ => json!({ "ok": false, "error": format!("unsupported method: {method}") }),
                }
            })
        });
        let _ = Rc::new(PageApi::new("boxcraft", Methods::default(), request)).install();

        let spec = AppSpec::new("boxcraft-web", "BoxCraft Web", Defaults::new([1000.0, 700.0], [790.0, 520.0]));
        let inbox_for_app = inbox.clone();
        let snapshot_for_app = status_snapshot.clone();
        let result = start_web(canvas, spec, move |_ctx| WebApp {
            state: AppState::new(initial_server),
            inbox: inbox_for_app,
            status_snapshot: snapshot_for_app,
        })
        .await;

        if let Some(loading) = document.get_element_by_id("boxcraft_loading") {
            loading.remove();
        }
        if let Err(error) = result {
            log::error!("boxcraft-web failed to start: {error:?}");
        }
    });
}

fn default_server_url(window: &web_sys::Window) -> String {
    // Only prefill the page's own origin when it uses TLS or loopback; never accept untrusted
    // query links so a crafted URL cannot steer the bearer token to another host.
    if let Ok(origin) = window.location().origin()
        && let Ok(parsed) = ServerUrl::parse(&origin)
        && (parsed.is_tls() || parsed.is_loopback())
    {
        return origin;
    }
    "http://127.0.0.1:8698".into()
}

struct WebApp {
    state: AppState,
    inbox: Rc<RefCell<VecDeque<Incoming>>>,
    status_snapshot: Rc<RefCell<Value>>,
}

impl ShellApp for WebApp {
    fn frame_input(&mut self) -> FrameInput {
        let mut root = RootEnv::new().mode(ModeChoice::Dark);
        root.values.set(EguiStyle::Theme);
        FrameInput::new(root)
    }

    fn logic(&mut self, ctx: &egui::Context) {
        while let Some(event) = self.inbox.borrow_mut().pop_front() {
            if let Some(outgoing) = self.state.apply(event) {
                spawn_request(ctx.clone(), self.inbox.clone(), outgoing);
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        let now_secs = js_sys::Date::now() / 1000.0;
        for outgoing in crate::ui::show(ui, &mut self.state, now_secs) {
            spawn_request(ui.ctx().clone(), self.inbox.clone(), outgoing);
        }
        *self.status_snapshot.borrow_mut() = self.state.public_status_json();
    }
}

fn spawn_request(ctx: egui::Context, inbox: Rc<RefCell<VecDeque<Incoming>>>, outgoing: Outgoing) {
    wasm_bindgen_futures::spawn_local(async move {
        let event = match outgoing {
            Outgoing::Pair { generation, server, code, expected_fingerprint } => {
                let result = pair_call(&server, &code, &expected_fingerprint).await;
                Incoming::Paired { generation, server, expected_fingerprint, result }
            }
            Outgoing::Connect { generation, server, token, pinned_fingerprint, expected_fingerprint } => {
                let result = async {
                    let (host_val, observed_fp) =
                        rpc_call(&server, &token, expected_fingerprint.as_deref(), Operation::Host {}).await?;
                    let report: HostReport = serde_json::from_value(host_val)
                        .map_err(|error| RpcError::Other(format!("Invalid host report: {error}")))?;
                    let session_fp = expected_fingerprint.as_deref().or(observed_fp.as_deref());
                    let (list_val, list_fp) = rpc_call(&server, &token, session_fp, Operation::List {}).await?;
                    let machines: Vec<Machine> = serde_json::from_value(list_val)
                        .map_err(|error| RpcError::Other(format!("Invalid machine list: {error}")))?;
                    Ok((report, machines, list_fp.or(observed_fp)))
                }
                .await;
                Incoming::Connected { generation, server, pinned_fingerprint, result }
            }
            Outgoing::CheckStatus { generation, server, token, expected_fingerprint, id } => {
                // Record the observation start time before the RPC so request latency counts toward
                // the 15-second freshness window.
                let now_secs = js_sys::Date::now() / 1000.0;
                let result = async {
                    let (val, _) =
                        rpc_call(&server, &token, expected_fingerprint.as_deref(), Operation::Status { id }).await?;
                    serde_json::from_value::<MachineStatus>(val)
                        .map_err(|error| RpcError::Other(format!("Invalid status reply: {error}")))
                }
                .await;
                Incoming::Status { generation, id, now_secs, result }
            }
            Outgoing::Preview { generation, server, token, expected_fingerprint, id, if_none_match, live_session } => {
                let result = async {
                    let (value, _) = rpc_call(
                        &server,
                        &token,
                        expected_fingerprint.as_deref(),
                        Operation::Preview { id, if_none_match },
                    )
                    .await?;
                    serde_json::from_value::<boxcraft_remote::GuestPreview>(value)
                        .map_err(|error| RpcError::Other(format!("Invalid guest preview: {error}")))
                }
                .await;
                let now_secs = js_sys::Date::now() / 1000.0;
                Incoming::Preview { generation, id, live_session, now_secs, result }
            }
            Outgoing::Input { generation, server, token, expected_fingerprint, id, live_session, input } => {
                let result = async {
                    let (val, _) =
                        rpc_call(&server, &token, expected_fingerprint.as_deref(), input.into_operation(id)).await?;
                    if val.get("id") != Some(&json!(id)) {
                        return Err(RpcError::Other("Server acknowledged a different machine.".into()));
                    }
                    Ok(())
                }
                .await;
                Incoming::Input { generation, id, live_session, result }
            }
            Outgoing::Control { generation, server, token, expected_fingerprint, id, target_name, control } => {
                let label = control.label();
                let result = async {
                    let (val, _) =
                        rpc_call(&server, &token, expected_fingerprint.as_deref(), control.operation(id)).await?;
                    if val.get("id") != Some(&json!(id)) {
                        return Err(RpcError::Other("Server acknowledged a different machine.".into()));
                    }
                    Ok(())
                }
                .await;
                Incoming::Controlled { generation, label, target_name, result }
            }
        };
        inbox.borrow_mut().push_back(event);
        ctx.request_repaint();
    });
}

async fn post_json(
    url: &str,
    bearer: Option<&str>,
    body: &str,
    expected_fingerprint: Option<&str>,
) -> Result<(String, Option<String>), RpcError> {
    let headers = web_sys::Headers::new().map_err(|e| RpcError::Other(format!("Headers error: {e:?}")))?;
    headers
        .set("Content-Type", "application/json")
        .map_err(|e| RpcError::Other(format!("Content-Type header error: {e:?}")))?;
    if let Some(token) = bearer {
        headers
            .set("Authorization", &format!("Bearer {token}"))
            .map_err(|e| RpcError::Other(format!("Authorization header error: {e:?}")))?;
    }

    let init = web_sys::RequestInit::new();
    init.set_method("POST");
    init.set_mode(web_sys::RequestMode::Cors);
    init.set_headers(&headers);
    init.set_body(&wasm_bindgen::JsValue::from_str(body));
    let signal = web_sys::AbortSignal::timeout_with_u32(15_000);
    init.set_signal(Some(&signal));

    let request = web_sys::Request::new_with_str_and_init(url, &init)
        .map_err(|e| RpcError::Other(format!("Could not construct request: {e:?}")))?;
    let window = web_sys::window().ok_or_else(|| RpcError::Other("Browser window unavailable".to_owned()))?;
    let resp_value = JsFuture::from(window.fetch_with_request(&request)).await.map_err(|_| {
        RpcError::Transport(
            "Network or CORS error reaching server. Verify the server is running and allows this browser origin."
                .to_owned(),
        )
    })?;
    let response: web_sys::Response =
        resp_value.dyn_into().map_err(|_| RpcError::Other("Unexpected fetch response object".to_owned()))?;
    let status = response.status();
    let observed_header = response.headers().get(HOST_FINGERPRINT_HEADER).ok().flatten();
    // Verify host identity before inspecting status codes or bodies.
    let verified_fingerprint =
        verify_http_response_fingerprint(status, expected_fingerprint, observed_header.as_deref())?;
    let text_promise =
        response.text().map_err(|e| RpcError::Transport(format!("Failed reading response body: {e:?}")))?;
    let text = JsFuture::from(text_promise)
        .await
        .map_err(|e| RpcError::Transport(format!("Failed awaiting response body: {e:?}")))?
        .as_string()
        .unwrap_or_default();
    if status != 200 {
        let detail = if let Ok(err_json) = serde_json::from_str::<Value>(&text)
            && let Some(msg) = err_json.get("error").and_then(Value::as_str)
        {
            format!("HTTP {status}: {msg}")
        } else {
            format!("HTTP {status} from server")
        };
        return Err(classify_http_status_error(status, detail));
    }
    Ok((text, verified_fingerprint))
}

async fn rpc_call(
    server: &ServerUrl,
    token: &str,
    expected_fingerprint: Option<&str>,
    operation: Operation,
) -> Result<(Value, Option<String>), RpcError> {
    let body = encode_request(operation).map_err(RpcError::Other)?;
    let (text, verified_fingerprint) = post_json(&server.rpc_url(), Some(token), &body, expected_fingerprint).await?;
    let decoded = decode_reply(text.as_bytes()).map_err(RpcError::Other)?;
    Ok((decoded, verified_fingerprint))
}

async fn pair_call(server: &ServerUrl, code: &str, expected_fingerprint: &str) -> Result<PairReply, RpcError> {
    let body = encode_pair_request(code.to_owned(), expected_fingerprint.to_owned()).map_err(RpcError::Other)?;
    let (text, _) = post_json(&server.pair_url(), None, &body, Some(expected_fingerprint)).await?;
    decode_pair_reply(text.as_bytes()).map_err(RpcError::Other)
}
