//! In-workspace BYOK AI Provider Settings view for Zed on WaOS4.
//!
//! Opens as a regular workspace tab (never a second OS window) and renders every registered
//! provider's settings view (`ApiKey`, `Inline`, or `SubPage`) in a responsive vertical layout
//! suited to both desktop and mobile viewports.

use std::sync::Arc;

use collections::{HashMap, HashSet};
use gpui::{
    AnyElement, AnyView, App, Context, Entity, EventEmitter, FocusHandle, Focusable, Render,
    ScrollHandle, SharedString, Subscription, Window, prelude::*,
};
use language_model::{
    ApiKeyConfiguration, IconOrSvg, InlineDescription, LanguageModelProvider,
    LanguageModelProviderId, LanguageModelRegistry, ProviderSettingsView,
};
use ui::{
    Button, ButtonLink, ButtonSize, ButtonStyle, Color, ConfiguredApiCard, Divider, DividerColor,
    Icon, IconSize, Label, LabelSize, WithScrollbar, prelude::*,
};
use ui_input::InputField;
use workspace::{
    Workspace,
    item::{Item, ItemEvent},
};

pub struct AgentSettingsView {
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    api_key_inputs: HashMap<LanguageModelProviderId, Entity<InputField>>,
    provider_views: HashMap<LanguageModelProviderId, AnyView>,
    expanded_subpages: HashSet<LanguageModelProviderId>,
    _subscriptions: Vec<Subscription>,
}

const COMPACT_VIEWPORT_WIDTH: gpui::Pixels = px(768.);

impl AgentSettingsView {
    pub fn open(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
        // On compact/phone viewports, open docks leave little or zero width for the center pane,
        // making a newly opened settings tab invisible behind the dock that triggered it.
        if window.viewport_size().width < COMPACT_VIEWPORT_WIDTH {
            workspace.close_all_docks(window, cx);
        }

        let existing = workspace
            .active_pane()
            .read(cx)
            .items()
            .find_map(|item| item.downcast::<AgentSettingsView>());

        if let Some(existing) = existing {
            workspace.activate_item(&existing, true, true, window, cx);
        } else {
            let view = cx.new(|cx| Self::new(window, cx));
            workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
        }
    }

    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        let registry = LanguageModelRegistry::global(cx);

        // Kick off authentication for all visible providers so persisted keys load immediately.
        let providers = registry.read(cx).visible_providers();
        for provider in providers {
            provider.authenticate(cx).detach();
        }

        let registry_subscription = cx.observe(&registry, |this, registry, cx| {
            let active_ids: HashSet<_> = registry
                .read(cx)
                .visible_providers()
                .into_iter()
                .map(|provider| provider.id())
                .collect();
            this.provider_views.retain(|id, _| active_ids.contains(id));
            this.api_key_inputs.retain(|id, _| active_ids.contains(id));
            this.expanded_subpages.retain(|id| active_ids.contains(id));
            cx.notify();
        });

        Self {
            focus_handle,
            scroll_handle: ScrollHandle::new(),
            api_key_inputs: HashMap::default(),
            provider_views: HashMap::default(),
            expanded_subpages: HashSet::default(),
            _subscriptions: vec![registry_subscription],
        }
    }

    fn save_api_key(
        &mut self,
        provider: &Arc<dyn LanguageModelProvider>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let provider_id = provider.id();
        let Some(input) = self.api_key_inputs.get(&provider_id).cloned() else {
            return;
        };
        let api_key = input.read(cx).text(cx).trim().to_string();
        if api_key.is_empty() {
            return;
        }
        input.update(cx, |field, cx| field.set_text("", window, cx));
        provider.set_api_key(Some(api_key), cx).detach_and_log_err(cx);
    }

    fn render_provider_section(
        &mut self,
        provider: &Arc<dyn LanguageModelProvider>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let provider_id = provider.id();
        let provider_name = provider.name().0;
        let is_authenticated = provider.is_authenticated(cx);

        let body = match provider.settings_view(cx) {
            Some(ProviderSettingsView::ApiKey(config)) => {
                self.render_api_key_section(provider, provider_name.clone(), config, window, cx)
            }
            Some(ProviderSettingsView::Inline(inline)) => {
                let view = self
                    .provider_views
                    .entry(provider_id.clone())
                    .or_insert_with(|| (inline.create_view)(window, cx))
                    .clone();
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .when_some(inline.title, |this, title| this.child(Label::new(title)))
                    .when_some(inline.description, |this, desc| {
                        this.child(render_inline_description(provider_name.clone(), desc))
                    })
                    .child(view)
                    .into_any_element()
            }
            Some(ProviderSettingsView::SubPage(subpage)) => {
                let is_expanded = self.expanded_subpages.contains(&provider_id);
                let expanded_view = if is_expanded {
                    Some(
                        self.provider_views
                            .entry(provider_id.clone())
                            .or_insert_with(|| (subpage.create_view)(window, cx))
                            .clone(),
                    )
                } else {
                    None
                };
                let toggle_id = format!("toggle-provider-{}", provider_id.0);
                let toggle_label = if is_expanded { "Hide" } else { "Configure" };
                let toggle_provider_id = provider_id.clone();

                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .justify_between()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .flex_1()
                                    .when_some(subpage.description, |this, desc| {
                                        this.child(render_inline_description(
                                            provider_name.clone(),
                                            desc,
                                        ))
                                    }),
                            )
                            .child(
                                Button::new(toggle_id, toggle_label)
                                    .style(ButtonStyle::Outlined)
                                    .size(ButtonSize::Compact)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if !this.expanded_subpages.remove(&toggle_provider_id) {
                                            this.expanded_subpages
                                                .insert(toggle_provider_id.clone());
                                        }
                                        cx.notify();
                                    })),
                            ),
                    )
                    .when_some(expanded_view, |this, view| {
                        this.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .pt_2()
                                .child(view),
                        )
                    })
                    .into_any_element()
            }
            None => div().into_any_element(),
        };

        let icon = match provider.icon() {
            IconOrSvg::Svg(path) => Icon::from_external_svg(path),
            IconOrSvg::Icon(name) => Icon::new(name),
        }
        .size(IconSize::Small)
        .color(Color::Muted);

        v_flex()
            .w_full()
            .min_w_0()
            .p_3()
            .gap_2()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(cx.theme().colors().elevated_surface_background.opacity(0.4))
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(icon)
                            .child(Label::new(provider_name)),
                    )
                    .when(is_authenticated, |this| {
                        this.child(
                            Label::new("Configured")
                                .size(LabelSize::XSmall)
                                .color(Color::Success),
                        )
                    }),
            )
            .child(Divider::horizontal().color(DividerColor::BorderFaded))
            .child(body)
            .into_any_element()
    }

    fn render_api_key_section(
        &mut self,
        provider: &Arc<dyn LanguageModelProvider>,
        provider_name: SharedString,
        config: ApiKeyConfiguration,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let provider_id = provider.id();

        if config.has_key {
            let configured_label = if config.is_from_env_var {
                "API Key Set in Environment Variable"
            } else {
                "API Key Configured"
            };
            let button_id = format!("reset-api-key-{}", provider_id.0);

            return ConfiguredApiCard::new(button_id, configured_label)
                .button_label("Reset Key")
                .disabled(config.is_from_env_var)
                .when(config.is_from_env_var, |this| {
                    this.tooltip_label(format!(
                        "To reset your API key, unset the {} environment variable.",
                        config.env_var_name
                    ))
                })
                .on_click({
                    let provider = provider.clone();
                    move |_, _, cx| {
                        provider.set_api_key(None, cx).detach_and_log_err(cx);
                    }
                })
                .into_any_element();
        }

        let input = self
            .api_key_inputs
            .entry(provider_id.clone())
            .or_insert_with(|| cx.new(|cx| InputField::new(window, cx, "Enter API key...")))
            .clone();

        let save_id = format!("save-api-key-{}", provider_id.0);
        let provider_for_confirm = provider.clone();
        let provider_for_click = provider.clone();

        v_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        Label::new("Get an API key from")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        ButtonLink::new(format!("{provider_name} dashboard"), config.api_key_url)
                            .no_icon(true)
                            .label_size(LabelSize::Small)
                            .label_color(Color::Accent),
                    )
                    .child(
                        Label::new(format!("(or set {}).", config.env_var_name))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .items_center()
                    .on_action(cx.listener(move |this, _: &menu::Confirm, window, cx| {
                        this.save_api_key(&provider_for_confirm, window, cx);
                    }))
                    .child(div().flex_1().min_w_0().child(input))
                    .child(
                        Button::new(save_id, "Save")
                            .style(ButtonStyle::Filled)
                            .size(ButtonSize::Medium)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.save_api_key(&provider_for_click, window, cx);
                            })),
                    ),
            )
            .into_any_element()
    }
}

fn render_inline_description(
    provider_name: SharedString,
    description: InlineDescription,
) -> AnyElement {
    match description {
        InlineDescription::ApiKeyUrl(url) => h_flex()
            .w_full()
            .min_w_0()
            .flex_wrap()
            .gap_1()
            .child(
                Label::new("To find an API key, visit the")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                ButtonLink::new(format!("{provider_name} dashboard"), url)
                    .no_icon(true)
                    .label_size(LabelSize::Small)
                    .label_color(Color::Accent),
            )
            .into_any_element(),
        InlineDescription::Text(text) => Label::new(text)
            .size(LabelSize::Small)
            .color(Color::Muted)
            .into_any_element(),
    }
}

impl Render for AgentSettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let providers = LanguageModelRegistry::read_global(cx).visible_providers();
        let sections: Vec<AnyElement> = providers
            .iter()
            .map(|provider| self.render_provider_section(provider, window, cx))
            .collect();

        let scroll_handle = self.scroll_handle.clone();

        div()
            .id("waos-agent-settings")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(
                v_flex()
                    .id("waos-agent-settings-scroll")
                    .size_full()
                    .track_scroll(&scroll_handle)
                    .overflow_y_scroll()
                    .p_4()
                    .pb_16()
                    .gap_4()
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(px(760.))
                            .mx_auto()
                            .gap_4()
                            .child(
                                h_flex()
                                    .w_full()
                                    .justify_between()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(
                                        v_flex()
                                            .max_w_full()
                                            .min_w_0()
                                            .gap_0p5()
                                            .child(
                                                Label::new("AI Providers")
                                                    .size(LabelSize::Large),
                                            )
                                            .child(
                                                Label::new(
                                                    "Configure BYOK API keys and endpoints. Keys are persisted locally in credentials.json.",
                                                )
                                                .size(LabelSize::Small)
                                                .color(Color::Muted),
                                            ),
                                    )
                                    .child(
                                        Button::new("open-settings-json", "Open settings.json")
                                            .style(ButtonStyle::Outlined)
                                            .size(ButtonSize::Compact)
                                            .on_click(|_, window, cx| {
                                                window.dispatch_action(
                                                    Box::new(zed_actions::OpenSettingsFile),
                                                    cx,
                                                );
                                            }),
                                    ),
                            )
                            .children(sections),
                    ),
            )
            .vertical_scrollbar_for(&scroll_handle, window, cx)
    }
}

impl EventEmitter<ItemEvent> for AgentSettingsView {}

impl Focusable for AgentSettingsView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for AgentSettingsView {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        "AI Settings".into()
    }

    fn show_toolbar(&self) -> bool {
        false
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }
}
