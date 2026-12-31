import assert from "node:assert/strict";
import { createServer } from "node:net";
import { test } from "node:test";
import { verifyListenerCleanup } from "./dev-verify.mjs";

test("listener cleanup requires TCP refusal, including a listener with no HTTP response", async () => {
  const server = createServer((socket) => socket.on("error", () => {}));
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  try {
    assert.deepEqual(await verifyListenerCleanup({ fixture: port }, { graceMs: 0 }), {
      fixture: { port, released: false },
    });
  } finally {
    await new Promise((resolve) => server.close(resolve));
  }
  assert.deepEqual(await verifyListenerCleanup({ fixture: port }, { graceMs: 0 }), {
    fixture: { port, released: true },
  });
});
