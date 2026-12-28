use crate::api::{fetch_qbit_instances, globe_mount, globe_pause, s_field};
use crate::components::dom;
use crate::state::AppState;
use leptos::prelude::*;

#[inline(never)]
fn globe_backend_btn(key: String, lbl: String) -> AnyView {
    let kc = key.clone();
    view! {
        <button class="globe-seg-btn" type="button" role="tab" aria-selected="false" data-gbackend=key>
            <span class="globe-dot"></span><span class="sensitive-text">{lbl}</span><span class="globe-seg-count" data-gcount=kc>"0"</span>
        </button>
    }
    .into_any()
}

#[inline(never)]
pub fn globe_view() -> AnyView {
    let app = expect_context::<AppState>();

    let c2d_ref = NodeRef::<leptos::html::Canvas>::new();
    Effect::new(move |_| {
        if let Some(el) = c2d_ref.get() {
            let st = web_sys::HtmlElement::style(el.as_ref());
            if st
                .get_property_value("display")
                .unwrap_or_default()
                .is_empty()
            {
                let _ = st.set_property("display", "none");
            }
        }
    });

    Effect::new(move |_| {
        if app.module_active("bt-external") && app.qbit_instances.get_untracked().is_empty() {
            fetch_qbit_instances(app);
        }
    });

    Effect::new(move |_| {
        let hash = app.globe_hash_filter.get();
        let backend = app.globe_backend_filter.get();
        let _inst_cnt = app.qbit_instances.with(Vec::len);
        let incog = app.incognito.get_untracked();
        // Mount on next microtask so DOM nodes exist in document.
        let cb = wasm_bindgen::closure::Closure::once(move || {
            globe_mount(hash.as_deref(), backend.as_deref());
            crate::state::sync_globe_privacy_mask(incog);
        });
        let _ = crate::api::window().set_timeout_with_callback_and_timeout_and_arguments_0(
            wasm_bindgen::JsCast::unchecked_ref(cb.as_ref()),
            0,
        );
        cb.forget();
    });

    Effect::new(move |_| {
        let incog = app.incognito.get();
        crate::state::sync_globe_privacy_mask(incog);
    });

    on_cleanup(move || {
        globe_pause();
    });

    let exit_label = move || app.prev_non_globe_route.get().title();
    let tools = dom::sig_bool(false);

    view! {
        <div class="page-wrap full-bleed">
            <section id="tab-globe" class="globe-section" aria-label="Swarm Globe">
                <div id="globe-stage" class="globe-stage" data-tools=move || tools.get().to_string() data-bt=move || app.module_active("bt-external").to_string() data-swarm=move || app.module_active("swarm").to_string()>
                    <canvas id="globe-canvas"></canvas>
                    <canvas id="globe-2d-canvas" node_ref=c2d_ref></canvas>
                    <canvas id="globe-label-canvas"></canvas>
                    <div id="globe-a11y-live" class="sr-only" aria-live="polite"></div>
                    <div id="globe-tooltip" class="globe-tooltip hidden"></div>

                    <div class="globe-hud-top">
                        <header class="globe-topbar" aria-label="Swarm Globe Controls">
                            <div class="globe-topbar-left">
                                <button id="globe-exit-btn" class="globe-exit-btn" type="button" data-gaction="exitGlobe" title="Return to previous view (Esc)">
                                    <span aria-hidden="true">"←"</span>
                                    <span id="globe-exit-label" class="sr-only">{exit_label}</span>
                                </button>
                                <div id="globe-backend-seg" class="globe-seg" role="tablist" aria-label="Download client source">
                                    <button class="globe-seg-btn active" type="button" role="tab" aria-selected="true" data-gbackend="all">
                                        <span class="globe-dot ok"></span><span>"All"</span><span class="globe-seg-count" data-gcount="all">"0"</span>
                                    </button>
                                    {dom::dyn_v_boxed(Box::new(move || {
                                        let insts = app.qbit_instances.get();
                                        let btns: Vec<AnyView> = if !app.module_active("bt-external") { vec![] } else if insts.len() > 1 {
                                            insts
                                                .iter()
                                                .filter_map(|i| {
                                                    let id = s_field(i, &["instance_id"]).to_string();
                                                    if id.is_empty() {
                                                        return None;
                                                    }
                                                    let name = s_field(i, &["display_name"]);
                                                    let lbl = if name.is_empty() { id.clone() } else { name.to_string() };
                                                    Some(globe_backend_btn(id, lbl))
                                                })
                                                .collect()
                                        } else {
                                            vec![globe_backend_btn("qbittorrent".to_string(), "qBittorrent".to_string())]
                                        };
                                        btns.into_any()
                                    }))}
                                </div>
                            </div>

                            <div class="globe-topbar-center">
                                <div class="globe-seg" role="tablist" aria-label="Visualization mode">
                                    <button class="globe-seg-btn active" type="button" role="tab" aria-selected="true" data-gmode="live">"Live"</button>
                                    <button class="globe-seg-btn" type="button" role="tab" aria-selected="false" data-gmode="timelapse">"Time-Lapse"</button>
                                    <button class="globe-seg-btn" type="button" role="tab" aria-selected="false" data-gmode="cumulative">"History"</button>
                                </div>
                            </div>

                            <div class="globe-topbar-right">
                                <div class="globe-kpi-strip" aria-label="Live swarm throughput">
                                    <span id="globe-stat-mapped" class="globe-kpi mono">"0 peers"</span>
                                    <span id="globe-stat-dl" class="globe-kpi mono is-dl">"↓ 0 B/s"</span>
                                    <span id="globe-stat-ul" class="globe-kpi mono is-ul">"↑ 0 B/s"</span>
                                    <span id="globe-stat-private" class="globe-kpi mono is-muted hidden">"Local: 0"</span>
                                    <span id="globe-stat-swarm" class="globe-kpi mono is-muted hidden">"Private Swarm: 0"</span>
                                </div>
                                <div class="globe-actions">
                                    <button type="button" class="globe-act-btn globe-tools-btn"
                                        aria-controls="globe-filters globe-backend-seg globe-map-key globe-camera"
                                        aria-expanded=move || tools.get().to_string()
                                        on:click=move |_| tools.update(|v| *v = !*v)>
                                        {move || if tools.get() { "Hide controls" } else { "Map controls" }}
                                    </button>
                                    <button id="globe-proj-btn" class="globe-act-btn" type="button" data-gaction="toggleProjection" title="Switch 3D Globe / 2D Equal Earth Map (M)">"2D Map"</button>
                                    <button id="globe-table-btn" aria-controls="globe-table-drawer" aria-expanded="false" class="globe-act-btn" type="button" data-gaction="toggleTable" title="Toggle Synchronized Peer List">"Peers"</button>
                                    <button id="globe-settings-btn" aria-controls="globe-settings-popover" aria-expanded="false" class="globe-act-btn" type="button" data-gaction="toggleSettings" title="City Atlas, Location & Map Layers">
                                        <span>"Map setup"</span>
                                        <span id="globe-setup-dot" class="globe-setup-dot hidden"></span>
                                    </button>
                                </div>
                            </div>
                        </header>

                        <div id="globe-filters" class="globe-filter-bar" aria-label="Torrent and direction filters">
                            <select id="globe-torrent-select" class="globe-select" aria-label="Filter by torrent">
                                <option value="">"All Active Torrents (0)"</option>
                            </select>
                            <div class="globe-seg compact" role="group" aria-label="Flow direction filter">
                                <button class="globe-seg-btn active" type="button" data-gdir="all">"All"</button>
                                <button class="globe-seg-btn" type="button" data-gdir="feeding_us">"Inbound"</button>
                                <button class="globe-seg-btn" type="button" data-gdir="we_feed">"Outbound"</button>
                                <button class="globe-seg-btn" type="button" data-gdir="choked">"Idle"</button>
                            </div>
                            <div class="globe-seg compact" role="group" aria-label="Route geometry">
                                <button class="globe-seg-btn active" type="button" data-groute="fiber" title="Estimated network routes">"Fiber"</button>
                                <button class="globe-seg-btn" type="button" data-groute="arc" title="Direct curves between locations">"Arcs"</button>
                            </div>
                        </div>

                        <div class="globe-callout-stack">
                            <div id="globe-pin-prompt" class="globe-callout hidden" role="status">
                                <strong>"Pick a point on the map"</strong>
                                <button type="button" class="btn sm" data-gaction="toggleSettings">"Cancel"</button>
                            </div>
                            <div id="globe-empty-banner" class="globe-empty-card hidden" role="status">
                                <div id="globe-empty-title" class="globe-empty-title">"No visible peers"</div>
                                <div id="globe-empty-desc" class="globe-empty-desc"></div>
                                <div id="globe-empty-actions" class="globe-empty-actions"></div>
                                <button type="button" id="globe-open-connection" class="btn sm hidden"
                                    on:click=move |_| {
                                        if app.module_active("bt-external") {
                                            app.open_setup(crate::state::SetupTarget::Connections)
                                        } else {
                                            app.open_modules("bt-external")
                                        }
                                    }>
                                    "Open connection setup"
                                </button>
                            </div>
                        </div>
                    </div>

                    <div id="globe-leaderboard" class="globe-leaderboard hidden">
                        <div class="globe-lb-head">"Top Sources (Inbound)"</div>
                        <div id="globe-top-sources" class="stack g-3 mb-10"></div>
                        <div class="globe-lb-head is-out">"Top Destinations (Outbound)"</div>
                        <div id="globe-top-dests" class="stack g-3"></div>
                    </div>

                    <aside id="globe-inspector" class="globe-drawer hidden" aria-label="Peer Inspector">
                        <div class="row mb-4">
                            <strong id="globe-insp-title" class="fs-14">"Peer"</strong>
                            <button class="btn xs" type="button" data-gaction="clearSelection">"Close"</button>
                        </div>
                        <div id="globe-insp-sub" class="field-hint mb-10"></div>
                        <div id="globe-insp-body" class="stack g-6"></div>
                    </aside>

                    <div id="globe-settings-popover" class="globe-popover hidden" role="dialog" aria-label="Globe Setup and Layers">
                        <div class="row globe-setup-head">
                            <strong>"Globe setup"</strong>
                            <button class="btn sm" type="button" data-gaction="toggleSettings">"Close"</button>
                        </div>
                        <div id="globe-privacy-note" class="field-hint hidden">"Turn off Private mode to change your location."</div>
                        <fieldset id="globe-location">
                            <legend>"Home location"</legend>
                            <div class="globe-search-wrap">
                                <div class="flex g-6">
                                    <input id="globe-home-search" aria-label="Find a city" class="sensitive-text f-1" type="search" placeholder="City, region or country" autocomplete="off" />
                                    <button id="globe-home-search-btn" class="btn" type="button" data-gaction="searchHomeLocation">"Search"</button>
                                </div>
                                <div id="globe-home-search-results" class="globe-search-results hidden" role="group" aria-label="Select a location" aria-live="polite"></div>
                            </div>
                            <div class="flex wrap g-6">
                                <button id="globe-droppin-btn" class="btn" type="button" data-gaction="startDropPin">"Pick on map"</button>
                                <button id="globe-reset-wan-btn" class="btn" type="button" data-gaction="resetHomeWan">"Use server IP"</button>
                            </div>
                            <details><summary>"Popular cities"</summary><div id="globe-home-presets" class="flex wrap g-4"></div></details>
                            <div class="globe-coordinates">
                                <label>"Pin name"<input id="globe-home-label" class="sensitive-text" maxlength="64" type="text" /></label>
                                <label>"Latitude"<input id="globe-home-lat" class="sensitive-text" type="number" step="0.01" min="-90" max="90" /></label>
                                <label>"Longitude"<input id="globe-home-lon" class="sensitive-text" type="number" step="0.01" min="-180" max="180" /></label>
                            </div>
                            <div id="globe-home-feedback" class="field-hint" role="status">"Choose a location, then save to move your home pin."</div>
                            <button class="btn primary" type="button" data-gaction="saveHome">"Save location"</button>
                        </fieldset>
                        <section class="globe-atlases">
                            <strong>"Offline peer details"</strong>
                            <p class="field-hint">"DB-IP Lite runs on your server. Peer addresses stay local."</p>
                            <div id="globe-atlas-status" class="field-hint">"Checking city data…"</div>
                            <div id="globe-atlas-install-wrap">
                                <button id="globe-atlas-dl-btn" class="btn" type="button" data-gaction="downloadAtlas">"Download city atlas"</button>
                            </div>
                            <div id="globe-asn-status" class="field-hint"></div>
                            <div id="globe-asn-install-wrap">
                                <button id="globe-asn-dl-btn" class="btn" type="button" data-gaction="downloadAsnAtlas">"Download network atlas"</button>
                            </div>
                            <div id="globe-download-feedback" class="field-hint" role="status"></div>
                        </section>
                        <details class="globe-layer-options">
                            <summary>"Map layers"</summary>
                            <div class="flex wrap g-10">
                                <label class="check-row"><input type="checkbox" checked=true data-glayer="subseaCables" />" Undersea Cables"</label>
                                <label class="check-row"><input type="checkbox" checked=true data-glayer="overlandCables" />" Overland Backbones"</label>
                                <label class="check-row"><input type="checkbox" checked=true data-glayer="satellites" />" Starlink LEO Satellites"</label>
                                <label class="check-row"><input type="checkbox" data-glayer="homeStarlink" />" Home on Starlink"</label>
                                <label class="check-row"><input type="checkbox" checked=true data-glayer="borders" />" Country Borders"</label>
                                <label class="check-row"><input type="checkbox" checked=true data-glayer="geoLabels" />" Country Labels"</label>
                                <label class="check-row"><input type="checkbox" checked=true data-glayer="pulses" />" Flow Pulses"</label>
                                <label class="check-row"><input type="checkbox" checked=true data-glayer="ripples" />" HAVE Ripples"</label>
                                <label class="check-row"><input type="checkbox" checked=true data-glayer="idleTethers" />" Idle Peer Tethers"</label>
                                <label class="check-row"><input type="checkbox" checked=true data-glayer="clusters" />" Hub Clusters"</label>
                                <label class="check-row"><input type="checkbox" checked=true data-glayer="terminator" />" Day/Night"</label>
                                <label class="check-row"><input type="checkbox" checked=true data-glayer="labels" />" Peer City Labels"</label>
                            </div>
                        </details>
                    </div>

                    <div id="globe-table-drawer" class="globe-table-drawer hidden">
                        <div class="row mb-6">
                            <strong class="fs-125">"Connected peers"</strong>
                            <button class="btn xs" type="button" data-gaction="toggleTable">"Hide"</button>
                        </div>
                        <div class="table-wrap">
                            <table>
                                <thead><tr><th>"Location"</th><th>"Client / Backend"</th><th>"Network / ASN"</th><th>"Down"</th><th>"Up"</th><th>"State / RTT"</th></tr></thead>
                                <tbody id="globe-peer-tbody"></tbody>
                            </table>
                        </div>
                    </div>

                    <div id="globe-map-key" class="globe-legend" aria-label="Map Legend and Privacy Mask">
                        <span class="globe-leg-item"><span class="globe-glyph is-in" aria-hidden="true">"↓"</span><span class="globe-swatch is-in"></span>"Inbound"</span>
                        <span class="globe-leg-item"><span class="globe-glyph is-out" aria-hidden="true">"↑"</span><span class="globe-swatch is-out"></span>"Outbound"</span>
                        <span class="globe-leg-item"><span class="globe-glyph is-both" aria-hidden="true">"⇅"</span><span class="globe-swatch is-both"></span>"Both"</span>
                        <span class="globe-leg-item"><span class="globe-glyph is-idle" aria-hidden="true">"◦"</span><span class="globe-swatch is-idle"></span>"Idle"</span>
                        <span class="globe-leg-item"><span class="globe-glyph is-home" aria-hidden="true">"⌂"</span><span class="globe-swatch is-home"></span>"Home"</span>
                        <button id="globe-priv-btn" class="globe-priv-pill" type="button" data-gaction="togglePrivacy" aria-pressed="false" title="Hide torrent names, networks and location details on this map">"Hide details"</button>
                    </div>

                    <div class="globe-dock">
                        <div id="globe-live-bar" class="flex g-10">
                            <span id="globe-replay-label" class="globe-live-badge mono">"LIVE"</span>
                            <button id="globe-live-pause-btn" class="btn xs" type="button" data-gaction="toggleLivePause">"Pause"</button>
                            <span class="field-hint">"Last 60s"</span>
                            <input id="globe-replay-slider" aria-label="Replay recent connections" class="w-150" type="range" min="0" max="0" value="0" />
                        </div>
                        <div id="globe-tl-bar" class="stack hidden g-6 mw-320">
                            <div id="globe-range-bar" class="flex g-4 jc-c">
                                <button class="chip" type="button" data-grange="1h">"1h"</button>
                                <button class="chip active" type="button" data-grange="24h">"24h"</button>
                                <button class="chip" type="button" data-grange="7d">"7d"</button>
                                <button class="chip" type="button" data-grange="30d">"30d"</button>
                                <button class="chip" type="button" data-grange="all">"All"</button>
                            </div>
                            <canvas id="globe-sparkline" class="h-28-r5" width="340" height="28"></canvas>
                            <div class="flex g-6">
                                <button id="globe-tl-play-btn" class="btn xs primary" type="button" data-gaction="toggleTimelapsePlay">"Play"</button>
                                <button id="globe-tl-speed-btn" class="btn xs" type="button" data-gaction="cycleTimelapseSpeed">"1x"</button>
                                <input id="globe-tl-slider" aria-label="Time-lapse position" class="f-1" type="range" min="0" max="0" value="0" />
                            </div>
                            <div id="globe-tl-ts" class="field-hint mono ta-c"></div>
                        </div>
                        <div id="globe-cum-bar" class="stack hidden g-6 ai-c">
                            <div class="flex wrap g-4 jc-c">
                                <button class="chip" type="button" data-grange="1h">"1h"</button>
                                <button class="chip active" type="button" data-grange="24h">"24h"</button>
                                <button class="chip" type="button" data-grange="7d">"7d"</button>
                                <button class="chip" type="button" data-grange="30d">"30d"</button>
                                <button class="chip" type="button" data-grange="all">"All"</button>
                                <span class="globe-dock-sep"></span>
                                <button class="chip active" type="button" data-glens="net">"Net Balance"</button>
                                <button class="chip" type="button" data-glens="sources">"Sources"</button>
                                <button class="chip" type="button" data-glens="destinations">"Destinations"</button>
                            </div>
                            <div id="globe-cum-summary" class="field-hint mono"></div>
                        </div>
                        <span class="globe-dock-sep"></span>
                        <button id="globe-snap-home-btn" class="globe-snap-btn" type="button" data-gaction="flyHome">
                            <span>"⌂"</span>
                            <span id="globe-snap-home-label">"Snap to Home"</span>
                        </button>
                    </div>

                    <div id="globe-camera" class="globe-cam-rail" aria-label="Camera Controls">
                        <button class="globe-cam-btn" type="button" data-gaction="zoomIn" title="Zoom In (+)" aria-label="Zoom In">"+"</button>
                        <button class="globe-cam-btn" type="button" data-gaction="zoomOut" title="Zoom Out (-)" aria-label="Zoom Out">"−"</button>
                        <button class="globe-cam-btn" type="button" data-gaction="flyHome" title="Home Anchor (H)" aria-label="Center on home">"⌂"</button>
                        <button class="globe-cam-btn" type="button" data-gaction="flyTopFlow" title="Focus busiest connection" aria-label="Focus busiest connection">"⚡"</button>
                        <button id="globe-orbit-btn" class="globe-cam-btn active" type="button" data-gaction="toggleOrbit" title="Rotate automatically" aria-label="Rotate automatically">"↻"</button>
                        <button class="globe-cam-btn" type="button" data-gaction="resetView" title="Reset View" aria-label="Reset View">"⟲"</button>
                    </div>
                </div>
            </section>
        </div>
    }
    .into_any()
}
