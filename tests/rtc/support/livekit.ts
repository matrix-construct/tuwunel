import { createHmac } from "node:crypto";

import { env } from "./env";

export interface Track {
    sid: string;
    type: string;
    source: string;
    muted?: boolean;
}

export interface Participant {
    sid: string;
    identity: string;
    state: string;
    tracks?: Track[];
}

export interface Room {
    sid: string;
    name: string;
    num_participants?: number;
    num_publishers?: number;
}

function base64url(input: Buffer | string): string {
    return Buffer.from(input).toString("base64url");
}

/** Signs a short-lived LiveKit admin token with the run's API key pair. */
function adminToken(room?: string): string {
    const now = Math.floor(Date.now() / 1000);
    const header = base64url(JSON.stringify({ alg: "HS256" }));
    const claims = base64url(
        JSON.stringify({
            iss: env.livekitApiKey,
            nbf: now - 5,
            exp: now + 60,
            video: { roomList: true, roomAdmin: true, ...(room ? { room } : {}) },
        }),
    );

    const signature = createHmac("sha256", env.livekitApiSecret).update(`${header}.${claims}`).digest();

    return `${header}.${claims}.${base64url(signature)}`;
}

/** The SFU's HTTP API lives at the same address as its WebSocket URL. */
function apiBase(): string {
    return env.livekitUrl.replace(/^ws/, "http");
}

async function roomService<T>(method: string, body: Record<string, unknown>, room?: string): Promise<T> {
    const response = await fetch(`${apiBase()}/twirp/livekit.RoomService/${method}`, {
        method: "POST",
        headers: { "Content-Type": "application/json", Authorization: `Bearer ${adminToken(room)}` },
        body: JSON.stringify(body),
    });

    if (!response.ok) {
        throw new Error(`LiveKit ${method}: ${response.status} ${await response.text()}`);
    }

    return (await response.json()) as T;
}

export async function listRooms(): Promise<Room[]> {
    return (await roomService<{ rooms?: Room[] }>("ListRooms", {})).rooms ?? [];
}

export async function listParticipants(room: string): Promise<Participant[]> {
    return (await roomService<{ participants?: Participant[] }>("ListParticipants", { room }, room)).participants ?? [];
}

/**
 * Every LiveKit room with its participants. The homeserver names rooms by a
 * hash of the Matrix room and slot, so a test finds its call by who is in it
 * rather than by name.
 */
export async function snapshot(): Promise<{ room: Room; participants: Participant[] }[]> {
    const rooms = await listRooms();

    return Promise.all(rooms.map(async (room) => ({ room, participants: await listParticipants(room.name) })));
}
