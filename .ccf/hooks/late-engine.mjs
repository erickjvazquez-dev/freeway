// The container engine at a TCP address on this machine, from when it is
// started: node late-engine.mjs PORT ENDPOINT. With DOCKER_HOST set to
// that address before, an engine that comes up after the server is a real one.
import net from "node:net";
const [port, endpoint] = process.argv.slice(2);
const path = endpoint.replace(/^npipe:\/\//, "").replace(/^unix:\/\//, "");
net.createServer({ allowHalfOpen: true }, (client) => {
  const engine = net.connect({ path, allowHalfOpen: true });
  client.pipe(engine).pipe(client);
  client.on("error", () => engine.destroy());
  engine.on("error", () => client.destroy());
}).listen(Number(port), "127.0.0.1");
