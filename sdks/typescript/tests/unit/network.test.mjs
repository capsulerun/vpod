import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { distPath } from "../helpers.mjs";

const { Sandbox } = await import(distPath("index.js"));

function recordingTransport({ networkBackend } = {}) {
    const calls = [];

    return {
        calls,
        networkBackend,
        ready: async () => 0,
        terminate() {},
        async call(call) {
            calls.push(call);

            switch (call.kind) {
                case "mount-snapshot":
                    return { snapshotPath: "snap/test.snap", byteLength: 0 };
                case "session-start":
                case "session-resume":
                    return 1n;
                default:
                    return undefined;
            }
        },
    };
}

const SNAPSHOT = { bytes: new Uint8Array(4), name: "test-256mb.snap" };

async function networkSentFor(network) {
    // A sockets transport, like Node's, so no browser backend is brought up.
    const transport = recordingTransport({ networkBackend: "sockets" });
    const sandbox = await Sandbox.create({ transport, snapshot: SNAPSHOT, network });

    await sandbox.commands.run("true").catch(() => {});
    return transport.calls.find((call) => call.kind === "session-start").network;
}

async function networkResumedWith(instance, options = {}) {
    const transport = recordingTransport({ networkBackend: "sockets" });
    await Sandbox.resume(instance, { transport, snapshot: SNAPSHOT, ...options });
    return transport.calls.find((call) => call.kind === "session-resume").network;
}

const suspended = (networkAllow) => ({
    id: "instance",
    snapshotId: "test-256mb",
    delta: new Uint8Array(8),
    ...(networkAllow === undefined ? {} : { networkAllow }),
});

describe("network", () => {
    it("lets the guest reach any host by default", async () => {
        assert.deepEqual(await networkSentFor(undefined), { allow: undefined });
    });

    it("treats true and an object without allow as open", async () => {
        assert.deepEqual(await networkSentFor(true), { allow: undefined });
        assert.deepEqual(await networkSentFor({}), { allow: undefined });
    });

    it("sends false as an empty allow list, not as open", async () => {
        assert.deepEqual(await networkSentFor(false), { allow: [] });
        assert.deepEqual(await networkSentFor({ allow: [] }), { allow: [] });
    });

    it("normalizes the hosts it sends", async () => {
        const sent = await networkSentFor({
            allow: ["PyPI.org.", "*.pythonhosted.org", "10.0.0.5"],
        });
        assert.deepEqual(sent, { allow: ["pypi.org", "*.pythonhosted.org", "10.0.0.5"] });
    });

    it("takes a single host as a string", async () => {
        assert.deepEqual(await networkSentFor({ allow: "pypi.org" }), { allow: ["pypi.org"] });
    });

    for (const entry of [
        "https://pypi.org",
        "pypi.org:443",
        "pypi.org/simple",
        "",
        "*.",
        "pypi..org",
        "*pypi.org",
        7,
    ]) {
        it(`refuses ${JSON.stringify(entry)} before starting anything`, async () => {
            const transport = recordingTransport();
            await assert.rejects(
                Sandbox.create({ transport, snapshot: SNAPSHOT, network: { allow: [entry] } }),
                /is not a host name/,
            );
            assert.equal(transport.calls.length, 0);
        });
    }

    it("refuses keys it does not know", async () => {
        await assert.rejects(
            Sandbox.create({
                transport: recordingTransport(),
                snapshot: SNAPSHOT,
                network: { deny: ["evil.example"] },
            }),
            /unknown keys/,
        );
    });

    it("keeps the suspended sandbox's allow list when resume does not set one", async () => {
        assert.deepEqual(await networkResumedWith(suspended(["pypi.org"])), {
            allow: ["pypi.org"],
        });
        assert.deepEqual(await networkResumedWith(suspended([])), { allow: [] });
    });

    it("lets resume replace the allow list, including opening it", async () => {
        const instance = suspended(["pypi.org"]);

        assert.deepEqual(await networkResumedWith(instance, { network: { allow: ["github.com"] } }), {
            allow: ["github.com"],
        });
        assert.deepEqual(await networkResumedWith(instance, { network: true }), {
            allow: undefined,
        });
    });

    it("resumes an instance saved without a policy as open", async () => {
        assert.deepEqual(await networkResumedWith(suspended(undefined)), { allow: undefined });
    });
});
