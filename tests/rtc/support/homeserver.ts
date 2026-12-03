import { createHmac, randomBytes } from "node:crypto";

import { env } from "./env";

export interface User {
    userId: string;
    localpart: string;
    password: string;
    accessToken: string;
}

async function call<T>(method: string, path: string, token?: string, body?: unknown): Promise<T> {
    const response = await fetch(`${env.homeserverUrl}${path}`, {
        method,
        headers: {
            "Content-Type": "application/json",
            ...(token ? { Authorization: `Bearer ${token}` } : {}),
        },
        body: body === undefined ? undefined : JSON.stringify(body),
    });

    if (!response.ok) {
        throw new Error(`${method} ${path}: ${response.status} ${await response.text()}`);
    }

    return (await response.json()) as T;
}

/**
 * Registers a fresh user through the shared-secret admin endpoint, so each
 * test owns its users and a rerun never collides with a leftover account.
 */
export async function registerUser(prefix: string): Promise<User> {
    const localpart = `${prefix}-${randomBytes(4).toString("hex")}`;
    const password = randomBytes(12).toString("hex");
    const path = "/_synapse/admin/v1/register";
    const { nonce } = await call<{ nonce: string }>("GET", path);
    const mac = createHmac("sha1", env.registrationSharedSecret)
        .update(`${nonce}\0${localpart}\0${password}\0notadmin`)
        .digest("hex");

    const registered = await call<{ user_id: string; access_token: string }>("POST", path, undefined, {
        nonce,
        username: localpart,
        password,
        admin: false,
        mac,
    });

    return { userId: registered.user_id, localpart, password, accessToken: registered.access_token };
}

/**
 * Creates a private room owned by `owner` with every `members` user joined.
 * Members may send call membership state, as in rooms clients create for
 * calls; the preset's state default would leave them unable to join one.
 */
export async function createJoinedRoom(owner: User, members: User[], name: string): Promise<string> {
    const { room_id: roomId } = await call<{ room_id: string }>(
        "POST",
        "/_matrix/client/v3/createRoom",
        owner.accessToken,
        {
            preset: "private_chat",
            name,
            invite: members.map((member) => member.userId),
            power_level_content_override: {
                events: { "org.matrix.msc3401.call.member": 0 },
            },
        },
    );

    for (const member of members) {
        await call("POST", `/_matrix/client/v3/join/${encodeURIComponent(roomId)}`, member.accessToken, {});
    }

    return roomId;
}
