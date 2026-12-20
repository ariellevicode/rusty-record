// Talks to the Android app's WebView over the Chrome DevTools protocol, for
// the emulator test. Usage:
//   node cdp.mjs <ws-url> eval '<js expression>'
//   node cdp.mjs <ws-url> invoke <command> '<json args>'
// Prints the result as JSON; exits 1 if the expression throws.
const [wsUrl, mode, a, b] = process.argv.slice(2);

const expr =
  mode === "invoke"
    ? `window.__TAURI_INTERNALS__.invoke(${JSON.stringify(a)}, ${b || "{}"})`
    : a;

const ws = new WebSocket(wsUrl);
await new Promise((resolve, reject) => {
  ws.onopen = resolve;
  ws.onerror = () => reject(new Error(`can't connect to ${wsUrl}`));
});
const reply = await new Promise((resolve) => {
  ws.onmessage = (m) => {
    const d = JSON.parse(m.data);
    if (d.id === 1) resolve(d);
  };
  ws.send(
    JSON.stringify({
      id: 1,
      method: "Runtime.evaluate",
      params: { expression: expr, awaitPromise: true, returnByValue: true, timeout: 60000 },
    }),
  );
});
ws.close();

const ex = reply.result?.exceptionDetails;
if (reply.error || ex) {
  const why = reply.error?.message ?? ex.exception?.value ?? ex.exception?.description ?? ex.text;
  console.error(`error: ${typeof why === "string" ? why : JSON.stringify(why)}`);
  process.exit(1);
}
console.log(JSON.stringify(reply.result?.result?.value ?? null));
