export interface NetworkPolicySpec {
    /**
     * The only hosts the guest may reach: `example.com`, `*.example.com` (one
     * label) or an IPv4 address. Left out, the guest may reach any host; an
     * empty list lets it reach none.
     */
    allow?: string | string[];
}

export type NetworkSpec = boolean | NetworkPolicySpec;

/** What the engine receives. `allow` of undefined lets the guest reach any host. */
export interface WireNetworkPolicy {
    allow: string[] | undefined;
}

const HOST_LABEL = "[a-z0-9_-]{1,63}";
const ALLOW_ENTRY = new RegExp(`^(\\*\\.)?${HOST_LABEL}(\\.${HOST_LABEL})*$`);
const MAX_HOST_LENGTH = 253;

function normalizeAllowEntry(entry: unknown): string {
    const host = typeof entry === "string" ? entry.toLowerCase().replace(/\.$/, "") : "";

    if (!ALLOW_ENTRY.test(host) || host.length > MAX_HOST_LENGTH) {
        throw new Error(
            `vpod: network allow entry ${JSON.stringify(entry)} is not a host name: use ` +
                `"example.com", "*.example.com" or an IPv4 address, without a scheme, port or path`,
        );
    }
    return host;
}

/**
 * Which hosts the guest may reach, or null for any host.
 *
 * A list, even an empty one, lets the guest reach only the hosts on it, so
 * `false` and `{ allow: [] }` are the same thing.
 */
export function networkAllowList(network: NetworkSpec | undefined): string[] | null {
    if (network === undefined || network === true) {
        return null;
    }
    if (network === false) {
        return [];
    }
    if (typeof network !== "object" || network === null || Array.isArray(network)) {
        throw new Error(
            `vpod: network must be a boolean or { allow }, got ${JSON.stringify(network)}`,
        );
    }

    const unknown = Object.keys(network).filter((key) => key !== "allow");
    if (unknown.length > 0) {
        throw new Error(
            `vpod: network has unknown keys ${JSON.stringify(unknown)}; the only one is "allow"`,
        );
    }

    const { allow } = network;
    if (allow === undefined) {
        return null;
    }

    const list = typeof allow === "string" ? [allow] : allow;
    if (!Array.isArray(list)) {
        throw new Error(
            `vpod: network allow must be a list of hosts, got ${JSON.stringify(allow)}`,
        );
    }

    return list.map(normalizeAllowEntry);
}

export function wireNetworkPolicy(allow: string[] | null): WireNetworkPolicy {
    return { allow: allow === null ? undefined : [...allow] };
}
