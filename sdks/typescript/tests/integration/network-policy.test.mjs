import assert from "node:assert/strict";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, describe, it } from "node:test";

import { distPath, locateSnapshot, skipReason } from "../helpers.mjs";

const TIMEOUT_SECONDS = 20;

describe("network allow list", { skip: skipReason() ?? false }, () => {
    let cacheDirectory;
    let sdk;

    before(async () => {
        cacheDirectory = mkdtempSync(join(tmpdir(), "vpod-cache-"));
        sdk = await import(distPath("node/index.js"));
    });

    after(() => {
        rmSync(cacheDirectory, { recursive: true, force: true });
    });

    async function create(options) {
        return sdk.Sandbox.create({
            transport: await sdk.createNodeTransport({ cacheDirectory }),
            snapshot: { path: locateSnapshot() },
            ...options,
        });
    }

    async function reaches(sandbox, url) {
        const result = await sandbox.commands.run(
            `wget -q -T ${TIMEOUT_SECONDS} -t 1 -O /dev/null ${url} && echo REACHED || echo REFUSED`,
            { timeout: TIMEOUT_SECONDS * 3 },
        );
        assert.match(result.stdout, /REACHED|REFUSED/, result.stderr);
        return result.stdout.includes("REACHED");
    }

    it("lets the guest reach only the hosts on the list", async () => {
        const sandbox = await create({ network: { allow: ["pypi.org"] } });
        try {
            assert.ok(await reaches(sandbox, "https://pypi.org/simple/six/"), "pypi.org was refused");
            assert.ok(!(await reaches(sandbox, "https://example.com/")), "example.com got through");
            assert.ok(!(await reaches(sandbox, "http://1.1.1.1/")), "a raw address got through");

            const lookup = await sandbox.commands.run("nslookup example.com 2>&1; true");
            assert.match(lookup.stdout, /NXDOMAIN/);
        } finally {
            await sandbox.close();
        }
    });

    it("takes network: false to mean nothing, under Node as well", async () => {
        const sandbox = await create({ network: false });
        try {
            assert.ok(!(await reaches(sandbox, "https://pypi.org/simple/six/")));
            assert.ok(!(await reaches(sandbox, "http://1.1.1.1/")));
        } finally {
            await sandbox.close();
        }
    });

    it("records each refusal in the trace", async () => {
        const sandbox = await create({ network: { allow: ["pypi.org"] }, trace: { network: true } });
        try {
            const result = await sandbox.commands.run(
                `wget -q -T ${TIMEOUT_SECONDS} -t 1 -O /dev/null https://example.com/; true`,
                { timeout: TIMEOUT_SECONDS * 3 },
            );
            const blocked = result.trace.events.filter((event) => event.kind === "net.blocked");

            assert.ok(
                blocked.some((event) => event.stage === "dns" && event.host === "example.com"),
                JSON.stringify(blocked),
            );
        } finally {
            await sandbox.close();
        }
    });

    it("keeps the allow list carried on a suspended instance", async () => {
        const sandbox = await create({ network: { allow: ["pypi.org"] } });
        let delta;
        try {
            await sandbox.commands.run("true");
            delta = await sandbox.suspend();
        } finally {
            await sandbox.close();
        }

        const resumed = await sdk.Sandbox.resume(
            { id: "kept", snapshotId: "alpine-3.23.0-256mb", delta, networkAllow: ["pypi.org"] },
            {
                transport: await sdk.createNodeTransport({ cacheDirectory }),
                snapshot: { path: locateSnapshot() },
            },
        );
        try {
            assert.ok(await reaches(resumed, "https://pypi.org/simple/six/"));
            assert.ok(!(await reaches(resumed, "https://example.com/")));
        } finally {
            await resumed.close();
        }
    });
});
