#!/usr/bin/env bash
# End-to-end test of the Android app on an emulator: start it, play a local
# song, keep playing in the background, media buttons, a link shared from
# another app, and a real YouTube download. Results go to $OUT/results.txt,
# with screenshots and the device log.
set -uo pipefail
APK="$1"
OUT="$2"
TONE="$3"
TONE_M4A="${4:-}"
PKG=com.rustyrecord.app
HERE="$(cd "$(dirname "$0")" && pwd)"
mkdir -p "$OUT"
FAILED=0

pass() { echo "PASS: $*" | tee -a "$OUT/results.txt"; }
fail() { echo "FAIL: $*" | tee -a "$OUT/results.txt"; FAILED=1; }
warn() { echo "WARN: $*" | tee -a "$OUT/results.txt"; }
shot() { adb exec-out screencap -p > "$OUT/$1.png" 2>/dev/null || true; }
finish() {
  shot final
  adb logcat -d -b main,system,crash,events > "$OUT/logcat.txt" 2>/dev/null || true
  if grep -q "FATAL EXCEPTION\|panicked at" "$OUT/logcat.txt"; then
    echo "FAIL: a crash shows in the device log" | tee -a "$OUT/results.txt"
    FAILED=1
  fi
  if [ "$FAILED" != 0 ]; then
    # Artifacts can be hard to open, so show the app's own log lines and any
    # crash right here in the job log.
    echo "--- device log (app, crashes) ---"
    echo "- how the app's process ended, if it did:"
    grep -E "com\.rustyrecord\.app" "$OUT/logcat.txt" | grep -iE "died|kill|anr|crash|not responding|lowmem|lmkd|Start proc|frozen|freez" | head -n 60 || true
    echo "- crashes and app output:"
    grep -E "AndroidRuntime|Fatal signal|FATAL|panicked|DEBUG   :|RustStdoutStderr|RustyRecord" "$OUT/logcat.txt" | head -n 150 || true
    echo "- ANR reports:"
    grep -E "ANR in |Reason: " "$OUT/logcat.txt" | head -n 20 || true
  fi
  echo "---"; cat "$OUT/results.txt"
  exit $FAILED
}
trap finish EXIT

adb install -r "$APK" || { fail "install the APK"; exit; }
pass "install the APK"
adb logcat -G 16M >/dev/null 2>&1 || true
adb logcat -c
adb shell am start -W -n "$PKG/.MainActivity"
sleep 15
pid=$(adb shell pidof "$PKG" | tr -d '\r')
[ -n "$pid" ] || { fail "app keeps running after start"; exit; }
pass "app starts and keeps running"

# The WebView can be recreated (or the app restarted by Android), so look up
# the app's DevTools socket and page again whenever a call needs them.
connect() {
  local p sock ws
  for _ in $(seq 1 15); do
    p=$(adb shell pidof "$PKG" | tr -d '\r')
    if [ -n "$p" ]; then
      sock=$(adb shell cat /proc/net/unix | tr -d '\r' | grep -o "webview_devtools_remote_$p" | head -1 || true)
      if [ -n "$sock" ]; then
        adb forward --remove tcp:9222 >/dev/null 2>&1 || true
        adb forward tcp:9222 "localabstract:$sock" >/dev/null
        ws=$(curl -s --max-time 5 localhost:9222/json | jq -r '[.[] | select(.type == "page")][0].webSocketDebuggerUrl // empty' 2>/dev/null || true)
        if [ -n "$ws" ]; then WS=$ws; return 0; fi
      fi
    fi
    sleep 2
  done
  return 1
}
cdp() {
  node "$HERE/cdp.mjs" "$WS" "$@" 2>/dev/null && return 0
  echo "(reconnecting to the app's WebView; app pid now: $(adb shell pidof "$PKG" | tr -d '\r'))" >&2
  connect && node "$HERE/cdp.mjs" "$WS" "$@"
}
connect || { fail "reach the app's WebView (DevTools)"; exit; }

n=0
for _ in $(seq 1 30); do
  n=$(cdp eval 'document.querySelectorAll(".app .bar").length' 2>/dev/null || echo 0)
  [ "$n" = "1" ] && break
  sleep 2
done
[ "$n" = "1" ] && pass "UI loads" || fail "UI loads"
shot 1-library

# ---- play a local song ----
info=$(cdp invoke get_info) || fail "get_info"
music=$(echo "$info" | jq -r .musicDir)
echo "music folder: $music"
adb shell mkdir -p "'$music/test'"
if adb push "$TONE" "$music/test/Test Tone - Sine 440.wav" >/dev/null; then
  want=1
  if [ -n "$TONE_M4A" ] && adb push "$TONE_M4A" "$music/test/Test Tone - Sine 660.m4a" >/dev/null; then want=2; fi
  added=$(cdp invoke import_folder "$(jq -nc --arg p "$music/test" '{path: $p}')")
  [ "$added" = "$want" ] && pass "import song files ($want)" || fail "import song files (got $added, wanted $want)"
  id=$(cdp invoke get_songs | jq '.[] | select(.title == "Sine 440") | .id')
  cdp invoke play_songs "{\"ids\":[$id],\"start\":0}" >/dev/null
  sleep 5
  st=$(cdp invoke get_player_state)
  echo "$st" | jq -c '{playing, position, duration, error}'
  if [ "$(echo "$st" | jq '.playing and .position > 2 and .error == null')" = "true" ]; then
    pass "local song plays (position moves)"
  else
    fail "local song plays: $(echo "$st" | jq -c '{playing, position, error}')"
  fi
  shot 2-playing

  # ---- background playback, notification, media buttons ----
  adb shell dumpsys activity services "$PKG" | grep -q PlaybackService \
    && pass "playback service runs in the foreground" || fail "playback service runs"
  adb shell dumpsys notification --noredact | grep -q "Sine 440" \
    && pass "media notification shows the song" || fail "media notification shows the song"
  adb shell cmd statusbar expand-notifications; sleep 2; shot 3-notification
  adb shell cmd statusbar collapse
  adb shell input keyevent KEYCODE_HOME
  p1=$(cdp invoke get_player_state | jq .position)
  sleep 6
  st=$(cdp invoke get_player_state)
  if [ "$(echo "$st" | jq --argjson p "$p1" '.playing and .position > $p + 3')" = "true" ]; then
    pass "keeps playing after leaving the app"
  else
    fail "keeps playing after leaving the app: $(echo "$st" | jq -c '{playing, position}')"
  fi
  # The key goes through Android's media session to the app's service and on
  # to the player, so check the player itself.
  playing() { cdp invoke get_player_state | jq .playing; }
  adb shell input keyevent KEYCODE_MEDIA_PAUSE; sleep 2
  [ "$(playing)" = "false" ] && pass "headset pause button" || fail "headset pause button"
  adb shell dumpsys media_session | tr -d '\r' | grep -A12 "com.rustyrecord.app" | grep -iE "state=|active=" | head -4 || true
  adb shell input keyevent KEYCODE_MEDIA_PLAY; sleep 2
  [ "$(playing)" = "true" ] && pass "headset play button" || fail "headset play button"
  p2=$(adb shell pidof "$PKG" | tr -d '\r')
  [ "$p2" = "$pid" ] && pass "app process survives pause/play in the background" || fail "app process survives pause/play in the background (pid $pid, now '$p2')"
  if [ "$want" = 2 ]; then
    m4a=$(cdp invoke get_songs | jq '.[] | select(.title == "Sine 660") | .id')
    cdp invoke play_songs "{\"ids\":[$m4a],\"start\":0}" >/dev/null
    sleep 5
    st=$(cdp invoke get_player_state)
    [ "$(echo "$st" | jq '.playing and .position > 2 and .error == null')" = "true" ] \
      && pass "M4A song plays (the format YouTube downloads use)" \
      || fail "M4A song plays: $(echo "$st" | jq -c '{playing, position, error}')"
  fi
  adb shell input keyevent KEYCODE_MEDIA_PAUSE; sleep 1
  adb shell am start -n "$PKG/.MainActivity" >/dev/null; sleep 2
else
  fail "copy a test song onto the emulator"
fi

# ---- a link shared from another app ----
adb shell am start -a android.intent.action.SEND -t text/plain \
  --es android.intent.extra.TEXT "https://youtu.be/jNQXAC9IVRw" -n "$PKG/.MainActivity" >/dev/null
sleep 4
url=$(cdp eval 'document.getElementById("url")?.value ?? null')
[ "$url" = '"https://youtu.be/jNQXAC9IVRw"' ] && pass "shared link opens the Download page" || fail "shared link opens the Download page (got $url)"
shot 4-shared

# ---- download from YouTube through the UI, then play it ----
cdp eval '(() => { const i = document.getElementById("url"); i.value = "https://www.youtube.com/watch?v=jNQXAC9IVRw"; i.dispatchEvent(new Event("input", { bubbles: true })); document.querySelector("[data-dl]").click(); return true; })()' >/dev/null
state=""
for _ in $(seq 1 60); do
  sleep 3
  state=$(cdp eval '(() => { const j = document.querySelector(".job"); return j ? j.className + " | " + j.querySelector(".msg").textContent : "no job"; })()')
  case "$state" in *done*|*failed*|*cancelled*) break ;; esac
done
echo "download: $state"
shot 5-download
case "$state" in
  *" done "*|*"job done"*)
    pass "download a YouTube video's audio: $state"
    id=$(cdp invoke get_songs | jq '[.[] | select(.ytId == "jNQXAC9IVRw")][0].id')
    cdp invoke play_songs "{\"ids\":[$id],\"start\":0}" >/dev/null
    sleep 5
    st=$(cdp invoke get_player_state)
    [ "$(echo "$st" | jq '.playing and .position > 2 and .error == null')" = "true" ] \
      && pass "downloaded song plays (M4A)" || fail "downloaded song plays: $(echo "$st" | jq -c '{playing, position, error}')"
    cdp invoke player_cmd '{"action":"pause"}' >/dev/null
    ;;
  *bot*|*"Sign in"*|*confirm*)
    warn "YouTube refused this server (it treats CI machines as bots): $state" ;;
  *) fail "download a YouTube video's audio: $state" ;;
esac
