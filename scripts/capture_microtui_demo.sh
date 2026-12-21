#!/usr/bin/env bash
# Reproducible real-terminal capture of Microchat + the real microtui plugin.
#
# Everything on screen is produced by target/release/microchat running the real
# microtui, microproviders, provider-commandcode-goat, and (for the live consent
# step) assistant-chat plugins. Only two capture-only adaptations exist:
#   * provider-opencode-go is copied under target/ and only its CHAT_URL constant
#     is pointed at a local loopback OpenAI-compatible mock endpoint;
#   * Alacritty is configured for a 120x31 grid at 960x496.
# All other behavior, including approval state, key handling, modals, chat
# routing, stats, and live plugin consent, is the real host/plugin code.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

OUT="target/gif-capture"
RUN="$OUT/run"
PROV_DIR="$OUT/provider-opencode-go-local"
XKEY="$OUT/xkey"
ALACRITTY_CONFIG="$OUT/alacritty.toml"
FRAMES_DIR="$RUN/frames"
FINAL_GIF="docs/images/microtui-demo.gif"

FFMPEG_PID=""
ALACRITTY_PID=""
MOCK_PID=""
XVFB_PID=""
DISPLAY_NUM=""

cleanup() {
    if [[ -n "$FFMPEG_PID" ]] && kill -0 "$FFMPEG_PID" 2>/dev/null; then
        kill -INT "$FFMPEG_PID" 2>/dev/null || true
        wait "$FFMPEG_PID" 2>/dev/null || true
    fi
    FFMPEG_PID=""
    if [[ -n "$ALACRITTY_PID" ]] && kill -0 "$ALACRITTY_PID" 2>/dev/null; then
        kill "$ALACRITTY_PID" 2>/dev/null || true
        wait "$ALACRITTY_PID" 2>/dev/null || true
    fi
    ALACRITTY_PID=""
    if [[ -n "$MOCK_PID" ]] && kill -0 "$MOCK_PID" 2>/dev/null; then
        kill "$MOCK_PID" 2>/dev/null || true
        wait "$MOCK_PID" 2>/dev/null || true
    fi
    MOCK_PID=""
    if [[ -n "$XVFB_PID" ]] && kill -0 "$XVFB_PID" 2>/dev/null; then
        kill "$XVFB_PID" 2>/dev/null || true
        wait "$XVFB_PID" 2>/dev/null || true
    fi
    XVFB_PID=""
}
trap cleanup EXIT INT TERM

mkdir -p "$OUT" "$RUN" "$FRAMES_DIR"
cp scripts/gif_capture_alacritty.toml "$ALACRITTY_CONFIG"
cc -O2 scripts/gif_capture_xkey.c -o "$XKEY" -lXtst -lX11

echo "==> building workspace host and plugins"
cargo build --release --workspace --quiet

echo "==> preparing capture-only loopback provider copy under target/"
mkdir -p "$PROV_DIR"
rm -rf "$PROV_DIR/src"
cp -r plugins/provider-opencode-go/src "$PROV_DIR/"
cp plugins/provider-opencode-go/Cargo.toml "$PROV_DIR/Cargo.toml"
sed -i '1i [workspace]' "$PROV_DIR/Cargo.toml"
sed -i \
    -e 's/^name = "microchat-plugin-provider-opencode-go"$/name = "microchat-plugin-provider-opencode-go-local-capture"/' \
    -e 's/^version.workspace = true$/version = "0.4.0"/' \
    -e 's#path = "../../crates/microchat-sdk"#path = "../../../crates/microchat-sdk"#' \
    "$PROV_DIR/Cargo.toml"
sed -i 's#https://opencode.ai/inference/go/openai/v1/chat/completions#http://127.0.0.1:18765/inference/go/openai/v1/chat/completions#' \
    "$PROV_DIR/src/lib.rs"
cargo build --release --manifest-path "$PROV_DIR/Cargo.toml" --quiet

echo "==> preparing isolated demo plugins/data under target/"
rm -rf "$RUN/demo" "$FRAMES_DIR"
mkdir -p "$RUN/demo/plugins" "$RUN/demo/data" "$FRAMES_DIR"
cp target/release/libmicrochat_microtui.so "$RUN/demo/plugins/"
cp target/release/libmicrochat_microproviders.so "$RUN/demo/plugins/"
cp target/release/libmicrochat_provider_commandcode_goat.so "$RUN/demo/plugins/"
cp "$PROV_DIR/target/release/libmicrochat_provider_opencode_go.so" "$RUN/demo/plugins/"

# Seed approval state through the real host consent flow (4 pending cards, 4 y answers).
printf 'y\ny\ny\ny\n/quit\n' | timeout 30 target/release/microchat \
    --plugins-dir "$RUN/demo/plugins" \
    --data-dir "$RUN/demo/data" > "$RUN/seed.log" 2>&1
enabled_count=$(grep -c '^enabled' "$RUN/demo/data/state.tsv" || true)
if [[ "$enabled_count" -ne 4 ]]; then
    echo "seeding did not enable 4 plugins (got $enabled_count); see $RUN/seed.log" >&2
    exit 1
fi

echo "==> starting local loopback provider mock"
rm -f "$RUN/mock.log" "$RUN/mock.stdout"
GIF_MOCK_PORT=18765 GIF_MOCK_DELAY=2.8 GIF_MOCK_LOG="$RUN/mock.log" \
    python3 scripts/gif_capture_mock_provider.py > "$RUN/mock.stdout" 2>&1 &
MOCK_PID=$!
for _ in $(seq 1 50); do
    if grep -q 'listening on' "$RUN/mock.log" 2>/dev/null; then
        break
    fi
    if ! kill -0 "$MOCK_PID" 2>/dev/null; then
        echo "mock server failed to start; see $RUN/mock.stdout" >&2
        exit 1
    fi
    sleep 0.1
done
if ! grep -q 'listening on' "$RUN/mock.log" 2>/dev/null; then
    echo "mock server did not report ready; see $RUN/mock.stdout" >&2
    exit 1
fi

echo "==> starting isolated Xvfb"
rm -f "$RUN/xvfb-display.txt" "$RUN/xvfb.log"
exec 9>"$RUN/xvfb-display.txt"
Xvfb -displayfd 9 -screen 0 960x496x24 -nolisten tcp > "$RUN/xvfb.log" 2>&1 &
XVFB_PID=$!
exec 9>&-
for _ in $(seq 1 50); do
    if [[ -s "$RUN/xvfb-display.txt" ]]; then
        break
    fi
    sleep 0.1
done
if [[ ! -s "$RUN/xvfb-display.txt" ]]; then
    echo "Xvfb did not report a display; see $RUN/xvfb.log" >&2
    exit 1
fi
DISPLAY_NUM=":$(tr -d '[:space:]' < "$RUN/xvfb-display.txt")"

echo "==> launching Alacritty 120x31 with real host + plugins"
env -u NO_COLOR COLORTERM=truecolor DISPLAY="$DISPLAY_NUM" LIBGL_ALWAYS_SOFTWARE=1 TERM=xterm-256color \
    alacritty --config-file "$ALACRITTY_CONFIG" \
    -e target/release/microchat \
    --plugins-dir "$RUN/demo/plugins" \
    --data-dir "$RUN/demo/data" > "$RUN/alacritty.log" 2>&1 &
ALACRITTY_PID=$!

ready=0
for _ in $(seq 1 80); do
    if DISPLAY="$DISPLAY_NUM" "$XKEY" focus >/dev/null 2>&1; then
        if DISPLAY="$DISPLAY_NUM" import -window root "$RUN/ready.png" >/dev/null 2>&1; then
            hex=$(magick "$RUN/ready.png" -format '%[hex:p{200,5}]' info: 2>/dev/null || true)
            if [[ "$hex" == "163A52" ]]; then
                ready=1
                break
            fi
        fi
    fi
    sleep 0.15
done
if [[ "$ready" -ne 1 ]]; then
    echo "Microchat TUI did not become ready; see $RUN/alacritty.log" >&2
    exit 1
fi

key() { DISPLAY="$DISPLAY_NUM" "$XKEY" key "$1"; }
ctrl() { DISPLAY="$DISPLAY_NUM" "$XKEY" ctrl "$1"; }
text() { DISPLAY="$DISPLAY_NUM" "$XKEY" text "$1" 5; }

echo "==> recording real terminal frames at 10fps"
ffmpeg -hide_banner -loglevel error -y \
    -f x11grab -draw_mouse 0 -framerate 10 -video_size 960x496 -i "$DISPLAY_NUM+0,0" \
    -r 10 -fps_mode cfr -c:v png -pix_fmt rgb24 "$FRAMES_DIR/frame-%04d.png" > "$RUN/ffmpeg.log" 2>&1 &
FFMPEG_PID=$!
start_ns=$(date +%s%N)

wait_to() {
    local target_ms="$1"
    local now_ns
    now_ns=$(date +%s%N)
    local delta_ns=$(( target_ms * 1000000 - (now_ns - start_ns) ))
    if (( delta_ns > 0 )); then
        local ms=$(( delta_ns / 1000000 ))
        local sleep_s
        printf -v sleep_s '%d.%03d' $(( ms / 1000 )) $(( ms % 1000 ))
        sleep "$sleep_s"
    fi
}

# Timeline (milliseconds since recording start).
wait_to 1400
key F2                      # show real Plugins + Host logs panels

wait_to 2900
key F2                      # hide panels

wait_to 3200
text '/p'
key Tab                     # slash-command completion popup
wait_to 4200
key Tab                     # cycle selection in popup
wait_to 4700
key Return                  # apply selected command completion
wait_to 5100
ctrl u

wait_to 5200
text '/key '
key Tab                     # real provider-key completion popup
wait_to 6200
key Down
wait_to 6700
key Return                  # apply /key opencode-go
wait_to 7050
ctrl u

wait_to 7150
text 'C'
key Tab                     # real path completion popup (Cargo.lock / Cargo.toml)
wait_to 8150
key Escape
wait_to 8300
ctrl u

wait_to 8500
text '/keys'
key Return                  # real key picker modal
wait_to 9700
key Down                    # select opencode-go
wait_to 10300
key Return                  # starts real /key opencode-go
wait_to 11300
text 'sk-demo-not-real-key' # dummy key, shown masked
wait_to 12500
key Return                  # save API key
wait_to 13500

text '/providers'
key Return
wait_to 15000
text '/provider opencode-go'
key Return
wait_to 16400
text '/model deepseek-v4-pro'
key Return
wait_to 17800
text '/new'
key Return                  # Session 2 tab becomes active
wait_to 18900
ctrl Page_Up                # cycle to Session 1
wait_to 19700
ctrl Page_Down              # cycle back to Session 2
wait_to 20400
text 'How do session tabs work?'
key Return                  # real chat job with real progress spinner and stats
wait_to 25500
key F2                      # show panels for live consent sidebar update
wait_to 26200
cp target/release/libmicrochat_assistant_chat.so "$RUN/demo/plugins/"
wait_to 28100
text 'y'
key Return                  # accept real live consent modal
wait_to 29800

echo "==> stopping recording"
kill -INT "$FFMPEG_PID" 2>/dev/null || true
wait "$FFMPEG_PID" 2>/dev/null || true
FFMPEG_PID=""

# Cleanly exit the real TUI after recording stops.
DISPLAY="$DISPLAY_NUM" "$XKEY" ctrl 'c' >/dev/null 2>&1 || true
sleep 0.2
DISPLAY="$DISPLAY_NUM" "$XKEY" ctrl 'c' >/dev/null 2>&1 || true
sleep 0.4

frame_count=$(find "$FRAMES_DIR" -maxdepth 1 -name 'frame-*.png' | wc -l)
echo "==> captured $frame_count frames"
if [[ "$frame_count" -lt 50 ]]; then
    echo "too few frames captured; see $RUN/ffmpeg.log" >&2
    exit 1
fi

echo "==> encoding optimized 960x496 10fps GIF"
ffmpeg -hide_banner -loglevel error -y \
    -framerate 10 -start_number 1 -i "$FRAMES_DIR/frame-%04d.png" \
    -vf "palettegen=max_colors=256:stats_mode=diff" -frames:v 1 "$RUN/palette.png"
ffmpeg -hide_banner -loglevel error -y \
    -framerate 10 -start_number 1 -i "$FRAMES_DIR/frame-%04d.png" \
    -i "$RUN/palette.png" \
    -lavfi "[0:v][1:v]paletteuse=dither=bayer:bayer_scale=5:diff_mode=rectangle" \
    -loop 0 "$FINAL_GIF"

cleanup
trap - EXIT INT TERM
echo "==> wrote $FINAL_GIF"
ls -l "$FINAL_GIF"
