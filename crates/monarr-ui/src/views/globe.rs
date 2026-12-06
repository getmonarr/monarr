use crate::api::{globe_mount, globe_pause};
use crate::state::AppState;
use leptos::prelude::*;

#[component]
pub fn GlobeView() -> impl IntoView {
    let app = expect_context::<AppState>();

    Effect::new(move |_| {
        let hash = app.globe_hash_filter.get();
        let backend = app.globe_backend_filter.get();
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

    view! {
        <div class="page-wrap full-bleed">
            <section id="tab-globe" class="globe-section" aria-label="Swarm Globe">
                <div id="globe-stage" class="globe-stage">
                    <canvas id="globe-canvas"></canvas>
                    <canvas id="globe-2d-canvas" style="display:none;"></canvas>
                    <canvas id="globe-label-canvas"></canvas>
                    <div id="globe-a11y-live" class="sr-only" aria-live="polite"></div>
                    <div id="globe-tooltip" class="globe-tooltip hidden"></div>

                    <div class="globe-hud-top">
                        <header class="globe-topbar" aria-label="Swarm Globe Controls">
                            <div class="globe-topbar-left">
                                <button id="globe-exit-btn" class="globe-exit-btn" type="button" data-gaction="exitGlobe" title="Return to previous view (Esc)">
                                    <span aria-hidden="true">"←"</span>
                                    <span id="globe-exit-label">{exit_label}</span>
                                </button>
                                <div id="globe-backend-seg" class="globe-seg" role="tablist" aria-label="Download client source">
                                    <button class="globe-seg-btn active" type="button" role="tab" aria-selected="true" data-gbackend="all">
                                        <span class="globe-dot ok"></span><span>"All"</span><span class="globe-seg-count" data-gcount="all">"0"</span>
                                    </button>
                                    <button class="globe-seg-btn" type="button" role="tab" aria-selected="false" data-gbackend="qbittorrent">
                                        <span class="globe-dot"></span><span>"qBittorrent"</span><span class="globe-seg-count" data-gcount="qbittorrent">"0"</span>
                                    </button>
                                    <button class="globe-seg-btn" type="button" role="tab" aria-selected="false" data-gbackend="native_bt">
                                        <span class="globe-dot"></span><span>"Monarr BT"</span><span class="globe-seg-count" data-gcount="native_bt">"0"</span>
                                    </button>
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
                                </div>
                                <div class="globe-actions">
                                    <button id="globe-proj-btn" class="globe-act-btn" type="button" data-gaction="toggleProjection" title="Switch 3D Globe / 2D Equal Earth Map (M)">"2D Map"</button>
                                    <button id="globe-table-btn" class="globe-act-btn" type="button" data-gaction="toggleTable" title="Toggle Synchronized Peer List">"Peers"</button>
                                    <button id="globe-settings-btn" class="globe-act-btn primary" type="button" data-gaction="toggleSettings" title="City Atlas, Location & Map Layers">
                                        <span>"Setup"</span>
                                        <span id="globe-setup-dot" class="globe-setup-dot hidden"></span>
                                    </button>
                                </div>
                            </div>
                        </header>

                        <div class="globe-filter-bar" aria-label="Torrent and direction filters">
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
                                <button class="globe-seg-btn active" type="button" data-groute="fiber">"Fiber"</button>
                                <button class="globe-seg-btn" type="button" data-groute="arc">"Arcs"</button>
                            </div>
                        </div>

                        <div class="globe-callout-stack">
                            <div id="globe-atlas-banner" class="globe-callout hidden" role="status">
                                <span class="globe-callout-text">"Country centroids active — install the free offline DB-IP City Atlas for city-level arcs."</span>
                                <button id="globe-atlas-banner-btn" class="btn xs primary" type="button" data-gaction="downloadAtlas">"Install City Atlas"</button>
                                <button class="globe-icon-close" type="button" data-gaction="dismissAtlasBanner" aria-label="Dismiss atlas notice">"×"</button>
                            </div>
                            <div id="globe-empty-banner" class="globe-empty-card hidden" role="status">
                                <div id="globe-empty-title" class="globe-empty-title">"No visible peers"</div>
                                <div id="globe-empty-desc" class="globe-empty-desc"></div>
                                <div id="globe-empty-actions" class="globe-empty-actions"></div>
                            </div>
                        </div>
                    </div>

                    <div id="globe-leaderboard" class="globe-leaderboard hidden">
                        <div class="globe-lb-head">"Top Sources (Inbound)"</div>
                        <div id="globe-top-sources" class="stack" style="gap:3px;margin-bottom:10px;"></div>
                        <div class="globe-lb-head is-out">"Top Destinations (Outbound)"</div>
                        <div id="globe-top-dests" class="stack" style="gap:3px;"></div>
                    </div>

                    <aside id="globe-inspector" class="globe-drawer hidden" aria-label="Peer Inspector">
                        <div class="row" style="margin-bottom:4px;">
                            <strong id="globe-insp-title" style="font-size:14px;">"Peer"</strong>
                            <button class="btn xs" type="button" data-gaction="clearSelection">"Close"</button>
                        </div>
                        <div id="globe-insp-sub" class="field-hint" style="margin-bottom:10px;"></div>
                        <div id="globe-insp-body" class="stack" style="gap:6px;"></div>
                    </aside>

                    <div id="globe-settings-popover" class="globe-popover hidden" role="dialog" aria-label="Globe Setup and Layers">
                        <div class="row" style="margin-bottom:10px;">
                            <strong style="font-size:14px;">"Swarm Globe Setup"</strong>
                            <button class="btn xs" type="button" data-gaction="toggleSettings">"Close"</button>
                        </div>
                        <div class="subbox stack" style="gap:8px;margin-bottom:10px;">
                            <div style="font-weight:600;font-size:12.5px;">"Offline City/District Atlas (Zero Peer Leaks)"</div>
                            <div id="globe-atlas-status" class="field-hint">"Checking status..."</div>
                            <div id="globe-atlas-install-wrap" class="stack" style="gap:6px;">
                                <button id="globe-atlas-dl-btn" class="btn sm primary" type="button" data-gaction="downloadAtlas">"Download Free City Atlas (DB-IP Lite)"</button>
                            </div>
                            <div id="globe-asn-status" class="field-hint"></div>
                            <div id="globe-asn-install-wrap" class="stack" style="gap:6px;">
                                <button id="globe-asn-dl-btn" class="btn sm" type="button" data-gaction="downloadAsnAtlas">"Download Free ASN/ISP Atlas"</button>
                            </div>
                        </div>
                        <div class="subbox stack" style="gap:8px;margin-bottom:10px;">
                            <div class="row">
                                <span style="font-weight:600;font-size:12.5px;">"Custom Location Override"</span>
                                <div class="flex" style="gap:4px;">
                                    <button id="globe-reset-wan-btn" class="btn xs" type="button" data-gaction="resetHomeWan">"Use WAN"</button>
                                    <button id="globe-droppin-btn" class="btn xs" type="button" data-gaction="startDropPin">"Click Globe"</button>
                                </div>
                            </div>
                            <div class="globe-search-wrap">
                                <div class="flex" style="gap:6px;">
                                    <input id="globe-home-search" class="sensitive-text" type="search" placeholder="Search city, state, ZIP, or country..." autocomplete="off" style="flex:1;" />
                                    <button id="globe-home-search-btn" class="btn xs" type="button" data-gaction="searchHomeLocation">"Search"</button>
                                </div>
                                <div id="globe-home-search-results" class="globe-search-results hidden" role="listbox"></div>
                            </div>
                            <div id="globe-home-presets" class="flex wrap" style="gap:4px;"></div>
                            <div class="flex wrap" style="gap:6px;">
                                <input id="globe-home-label" class="sensitive-text" type="text" placeholder="Label" style="flex:1;min-width:110px;" />
                                <input id="globe-home-lat" class="sensitive-text" type="number" step="0.01" placeholder="Lat" style="width:76px;" />
                                <input id="globe-home-lon" class="sensitive-text" type="number" step="0.01" placeholder="Lon" style="width:76px;" />
                                <button class="btn xs primary" type="button" data-gaction="saveHome">"Save"</button>
                            </div>
                        </div>
                        <div class="subbox stack" style="gap:6px;">
                            <div style="font-weight:600;font-size:12.5px;">"Cartographic Layers"</div>
                            <div class="flex wrap" style="gap:10px;">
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
                        </div>
                    </div>

                    <div id="globe-table-drawer" class="globe-table-drawer hidden">
                        <div class="row" style="margin-bottom:6px;">
                            <strong style="font-size:12.5px;">"Synchronized Peer List (Zero-IP Privacy)"</strong>
                            <button class="btn xs" type="button" data-gaction="toggleTable">"Hide"</button>
                        </div>
                        <div class="table-wrap" style="max-height:200px;">
                            <table>
                                <thead><tr><th>"Location"</th><th>"Client / Backend"</th><th>"Network / ASN"</th><th>"Down"</th><th>"Up"</th><th>"State / RTT"</th></tr></thead>
                                <tbody id="globe-peer-tbody"></tbody>
                            </table>
                        </div>
                    </div>

                    <div class="globe-legend" aria-label="Map Legend and Privacy Mask">
                        <span class="globe-leg-item"><span class="globe-glyph is-in" aria-hidden="true">"↓"</span><span class="globe-swatch is-in"></span>"Inbound"</span>
                        <span class="globe-leg-item"><span class="globe-glyph is-out" aria-hidden="true">"↑"</span><span class="globe-swatch is-out"></span>"Outbound"</span>
                        <span class="globe-leg-item"><span class="globe-glyph is-both" aria-hidden="true">"⇅"</span><span class="globe-swatch is-both"></span>"Both"</span>
                        <span class="globe-leg-item"><span class="globe-glyph is-idle" aria-hidden="true">"◦"</span><span class="globe-swatch is-idle"></span>"Idle"</span>
                        <span class="globe-leg-item"><span class="globe-glyph is-home" aria-hidden="true">"⌂"</span><span class="globe-swatch is-home"></span>"Home"</span>
                        <button id="globe-priv-btn" class="globe-priv-pill" type="button" data-gaction="togglePrivacy">"Zero-IP"</button>
                    </div>

                    <div class="globe-dock">
                        <div id="globe-live-bar" class="flex" style="gap:10px;">
                            <span id="globe-replay-label" class="globe-live-badge mono">"LIVE"</span>
                            <button id="globe-live-pause-btn" class="btn xs" type="button" data-gaction="toggleLivePause">"Pause"</button>
                            <span class="field-hint">"60s Buffer"</span>
                            <input id="globe-replay-slider" type="range" min="0" max="0" value="0" style="width:150px;" />
                        </div>
                        <div id="globe-tl-bar" class="stack hidden" style="gap:6px;min-width:320px;">
                            <div id="globe-range-bar" class="flex" style="gap:4px;justify-content:center;">
                                <button class="chip" type="button" data-grange="1h">"1h"</button>
                                <button class="chip active" type="button" data-grange="24h">"24h"</button>
                                <button class="chip" type="button" data-grange="7d">"7d"</button>
                                <button class="chip" type="button" data-grange="30d">"30d"</button>
                                <button class="chip" type="button" data-grange="all">"All"</button>
                            </div>
                            <canvas id="globe-sparkline" width="340" height="28" style="width:100%;height:28px;border-radius:5px;"></canvas>
                            <div class="flex" style="gap:6px;">
                                <button id="globe-tl-play-btn" class="btn xs primary" type="button" data-gaction="toggleTimelapsePlay">"Play"</button>
                                <button id="globe-tl-speed-btn" class="btn xs" type="button" data-gaction="cycleTimelapseSpeed">"1x"</button>
                                <input id="globe-tl-slider" type="range" min="0" max="0" value="0" style="flex:1;" />
                            </div>
                            <div id="globe-tl-ts" class="field-hint mono" style="text-align:center;"></div>
                        </div>
                        <div id="globe-cum-bar" class="stack hidden" style="gap:6px;align-items:center;">
                            <div class="flex wrap" style="gap:4px;justify-content:center;">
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

                    <div class="globe-cam-rail" aria-label="Camera Controls">
                        <button class="globe-cam-btn" type="button" data-gaction="zoomIn" title="Zoom In (+)">"+"</button>
                        <button class="globe-cam-btn" type="button" data-gaction="zoomOut" title="Zoom Out (-)">"−"</button>
                        <button class="globe-cam-btn" type="button" data-gaction="flyHome" title="Home Anchor (H)">"⌂"</button>
                        <button class="globe-cam-btn" type="button" data-gaction="flyTopFlow" title="Focus Top Peer">"⚡"</button>
                        <button id="globe-orbit-btn" class="globe-cam-btn active" type="button" data-gaction="toggleOrbit" title="Auto-Orbit">"↻"</button>
                        <button class="globe-cam-btn" type="button" data-gaction="resetView" title="Reset View">"⟲"</button>
                    </div>
                </div>
            </section>
        </div>
    }
}
