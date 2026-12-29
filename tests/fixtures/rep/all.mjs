const plain = (k, v) => k === "elapsedTimeMs" || k === "perf" ? undefined : v instanceof Set ? { set: [...v] } : v instanceof Error ? { error: v.message } : typeof v === "function" ? "[function]" : k === "console" ? "[console]" : v;
const show = (n) => (...a) => console.log(n + " " + JSON.stringify(a, plain));
export function getReporter(settings, config) {
  show("get")(settings, config);
  const r = {};
  for (const n of ["issue", "info", "debug", "progress", "error", "result"]) r[n] = show(n);
  if (settings?.features) r.features = settings.features;
  return r;
}
