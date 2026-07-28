use std::time::Instant;

use gpui::{
    App, AppContext, Application, Context, Focusable, FontWeight, IntoElement, KeyBinding, Menu,
    MenuItem, QuitMode, Render, Role, Window, actions, div, prelude::*, px,
};
use perseval_service::{PersevalConfigV1, ServiceRuntime};

use super::runtime_mode::RuntimeMode;
use super::window::workbench_window;
use crate::components::init_text_input;
use crate::design::Theme;
use crate::screens::failure_inbox::init_key_bindings as init_failure_inbox_key_bindings;
use crate::screens::trace_fixture::{Workbench as TraceFixtureWorkbench, WorkbenchSettings};
use crate::screens::workbench_shell::{WorkbenchShell, init_key_bindings};

const PROFILE_STARTUP_ENV: &str = "PERSEVAL_PROFILE_STARTUP";

actions!(perseval_app, [Quit]);

struct StartupErrorScreen {
    title: &'static str,
    guidance: &'static str,
    detail: String,
}

impl StartupErrorScreen {
    fn new(title: &'static str, guidance: &'static str, detail: String) -> Self {
        Self {
            title,
            guidance,
            detail,
        }
    }
}

impl Render for StartupErrorScreen {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let accessible_summary = format!(
            "Startup blocked. {}. {} Technical detail: {}",
            self.title, self.guidance, self.detail
        );
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(Theme::BG)
            .p_8()
            .child(
                div()
                    .id("startup-error")
                    .role(Role::Alert)
                    .aria_label(accessible_summary)
                    .tab_index(0)
                    .w_full()
                    .max_w(px(620.))
                    .rounded_md()
                    .border_1()
                    .border_color(Theme::BORDER)
                    .bg(Theme::PANEL)
                    .p_8()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(Theme::RED)
                            .child("Startup blocked"),
                    )
                    .child(
                        div()
                            .mt_3()
                            .text_2xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(Theme::TEXT)
                            .child(self.title),
                    )
                    .child(
                        div()
                            .mt_3()
                            .text_sm()
                            .text_color(Theme::MUTED)
                            .child(self.guidance),
                    )
                    .child(
                        div()
                            .mt_5()
                            .rounded_sm()
                            .border_1()
                            .border_color(Theme::BORDER)
                            .bg(Theme::BG)
                            .p_3()
                            .text_xs()
                            .text_color(Theme::DIM)
                            .child(self.detail.clone()),
                    ),
            )
    }
}

fn application() -> Application {
    gpui_platform::application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .with_assets(crate::icons::PersevalAssets)
}

fn init_app_lifecycle(cx: &mut App) {
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.bind_keys([KeyBinding::new("cmd-q", Quit, None)]);
    cx.set_menus([Menu::new("Perseval").items([MenuItem::action("Quit Perseval", Quit)])]);
}

pub struct PersevalApp {
    runtime: ServiceRuntime,
}

impl PersevalApp {
    pub fn new() -> Self {
        Self {
            runtime: ServiceRuntime::embedded_gui(),
        }
    }

    pub fn runtime(&self) -> ServiceRuntime {
        self.runtime.clone()
    }

    pub fn run(self) {
        match RuntimeMode::detect() {
            RuntimeMode::Embedded => self.run_live(),
            RuntimeMode::Fixture => self.run_fixture(),
        }
    }

    fn run_fixture(self) {
        let profile_started = std::env::var_os(PROFILE_STARTUP_ENV).map(|_| Instant::now());
        let catalog = self.runtime.trace_catalog();
        if let Some(started) = profile_started {
            eprintln!(
                "perseval_profile catalog_ready_ms={:.3}",
                started.elapsed().as_secs_f64() * 1_000.0
            );
        }
        let settings = WorkbenchSettings::from_environment();
        application().run(move |cx: &mut App| {
            init_app_lifecycle(cx);
            init_text_input(cx);
            cx.open_window(workbench_window("Perseval — Trace Workbench"), |_, cx| {
                cx.new(move |_| TraceFixtureWorkbench::new(catalog, settings, profile_started))
            })
            .expect("open Perseval window");
            cx.activate(true);
        });
    }

    fn run_live(self) {
        let config = match PersevalConfigV1::load() {
            Ok(config) => config,
            Err(error) => {
                self.run_startup_error(
                    "Perseval couldn’t load its settings",
                    "Quit Perseval, correct the reported configuration or environment override, \
                     then reopen the app.",
                    error.to_string(),
                );
                return;
            }
        };
        let shell_config = config.clone();
        let runtime = match ServiceRuntime::start_embedded(config) {
            Ok(runtime) => runtime,
            Err(error) => {
                self.run_startup_error(
                    "Perseval couldn’t open this workspace",
                    "Another Perseval process may be using it. Stop any Perseval MCP connection \
                     or other copy of Perseval, then reopen the app.",
                    error.to_string(),
                );
                return;
            }
        };
        let mcp_workspace =
            perseval_mcp::ipc::McpWorkspaceServer::start(&shell_config, runtime.clone())
                .map_err(|error| eprintln!("perseval: MCP workspace service unavailable: {error}"))
                .ok();
        let service = runtime.live().expect("live service is available").clone();
        let (snapshot, subscription) = runtime
            .snapshot_and_subscribe()
            .expect("take initial trace snapshot");
        let runtime_for_window = runtime.clone();
        application().run(move |cx: &mut App| {
            init_app_lifecycle(cx);
            init_key_bindings(cx);
            init_failure_inbox_key_bindings(cx);
            // Register the context-specific input bindings after global workbench
            // shortcuts so Escape clears an active field before it bubbles to
            // dismiss the surrounding surface.
            init_text_input(cx);
            let service = service.clone();
            cx.open_window(
                workbench_window("Perseval — Live Trace Workbench"),
                |window, cx| {
                    let shell = cx.new(move |cx| {
                        WorkbenchShell::new(&shell_config, service, snapshot, subscription, cx)
                    });
                    shell.focus_handle(cx).focus(window, cx);
                    shell
                },
            )
            .expect("open Perseval live window");
            cx.activate(true);
        });
        if let Some(mcp_workspace) = mcp_workspace {
            mcp_workspace.shutdown();
        }
        runtime_for_window.shutdown();
    }

    fn run_startup_error(self, title: &'static str, guidance: &'static str, detail: String) {
        eprintln!("perseval: startup failed: {detail}");
        application().run(move |cx: &mut App| {
            init_app_lifecycle(cx);
            cx.open_window(workbench_window("Perseval — Startup blocked"), |_, cx| {
                cx.new(move |_| StartupErrorScreen::new(title, guidance, detail))
            })
            .expect("open Perseval startup error window");
            cx.activate(true);
        });
    }
}

impl Default for PersevalApp {
    fn default() -> Self {
        Self::new()
    }
}
