// Compare two freeway binaries: alternate them ROUNDS times and report, for
// each measure, the median and the range of each build. A difference is only
// called real when the two ranges do not overlap, or when the new build is on
// the same side of the old one in every round (the machine drifts between
// rounds, which widens the ranges without changing which build is faster).
//   node .ccf/hooks/bench-compare.mjs <bench-exe> <old-binary> <new-binary> [rounds] [requests]
import { execFileSync } from "node:child_process";

const [bench, oldBin, newBin, roundsArg, requestsArg] = process.argv.slice(2);
if (!bench || !oldBin || !newBin) {
  console.error("usage: bench-compare.mjs <bench-exe> <old-binary> <new-binary> [rounds] [requests]");
  process.exit(2);
}
const rounds = Number(roundsArg || 5);
const requests = String(requestsArg || 50000);

const run = (bin) => JSON.parse(execFileSync(bench, [bin, requests], { encoding: "utf8" }));
const flat = (r) => ({
  "proxy 64 conn, req/s": r.proxy_64_connections.rps,
  "proxy 64 conn, p50 ms": r.proxy_64_connections.p50_ms,
  "proxy 64 conn, p99 ms": r.proxy_64_connections.p99_ms,
  "proxy 1 conn, req/s": r.proxy_1_connection.rps,
  "app direct 64 conn, req/s": r.app_direct_64_connections.rps,
  "API list, req/s": r.api_list_projects_16_connections.rps,
  "first deploy, ms": r.first_deploy_ms,
  "redeploy median, ms": r.redeploy_ms_median_of_6,
  "errors": r.proxy_64_connections.errors + r.proxy_1_connection.errors + r.api_list_projects_16_connections.errors,
  "binary, bytes": r.binary_bytes,
});

const samples = { old: [], new: [] };
for (let i = 0; i < rounds; i++) {
  // Alternate the order too, so neither build always runs on a warmer machine.
  for (const which of i % 2 ? ["new", "old"] : ["old", "new"]) {
    samples[which].push(flat(run(which === "old" ? oldBin : newBin)));
    process.stderr.write(".");
  }
}
process.stderr.write("\n");

const stats = (xs) => {
  const s = [...xs].sort((a, b) => a - b);
  return { median: s[Math.floor(s.length / 2)], min: s[0], max: s[s.length - 1] };
};
const fmt = (n) => (Math.abs(n) >= 100 ? Math.round(n).toLocaleString("en-US") : String(Math.round(n * 100) / 100));
console.log(`| Measure | Old: median (range) | New: median (range) | Change in median | Ranges overlap | New higher in rounds | Median change within a round |`);
console.log(`|---|---|---|---|---|---|---|`);
for (const key of Object.keys(samples.old[0])) {
  const o = stats(samples.old.map((s) => s[key]));
  const n = stats(samples.new.map((s) => s[key]));
  const change = o.median ? ((n.median - o.median) / o.median) * 100 : 0;
  const overlap = o.min <= n.max && n.min <= o.max;
  // The machine drifts between rounds, so also compare each round's pair.
  const pairs = samples.old.map((old, i) => [old[key], samples.new[i][key]]);
  const higher = pairs.filter(([a, b]) => b > a).length;
  const within = stats(pairs.filter(([a]) => a).map(([a, b]) => ((b - a) / a) * 100));
  console.log(
    `| ${key} | ${fmt(o.median)} (${fmt(o.min)}–${fmt(o.max)}) | ${fmt(n.median)} (${fmt(n.min)}–${fmt(n.max)}) | ${change >= 0 ? "+" : ""}${change.toFixed(1)}% | ${overlap ? "yes" : "no"} | ${higher} of ${rounds} | ${within.median === undefined ? "" : (within.median >= 0 ? "+" : "") + within.median.toFixed(1) + "%"} |`
  );
}
console.log(`\n${rounds} alternated rounds, ${requests} requests per load test.`);
