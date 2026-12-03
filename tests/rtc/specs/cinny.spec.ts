import { expect, test, type TestInfo } from "@playwright/test";

import { Cinny } from "../support/cinny";
import { createJoinedRoom, registerUser } from "../support/homeserver";
import { snapshot, type Participant } from "../support/livekit";

// LiveKit reports a track's source as its enum name.
function publishes(participant: Participant, source: string): boolean {
    return (participant.tracks ?? []).some((track) => track.source === source && !track.muted);
}

/**
 * Waits until LiveKit itself holds one room with exactly `count` participants,
 * each publishing every track source in `sources`. LiveKit holds only the
 * homeserver's key pair, so every one of these sessions joined with a token the
 * homeserver issued.
 */
async function expectPublishers(testInfo: TestInfo, count: number, sources: string[]): Promise<void> {
    let rooms: Awaited<ReturnType<typeof snapshot>> = [];

    await expect
        .poll(
            async () => {
                rooms = await snapshot();

                return rooms.some(
                    ({ participants }) =>
                        participants.length === count &&
                        participants.every((p) => sources.every((source) => publishes(p, source))),
                );
            },
            {
                timeout: 60_000,
                message: `a LiveKit room with exactly ${count} participants, each publishing ${sources.join(" and ")}`,
            },
        )
        .toBe(true);

    await testInfo.attach("livekit.json", { body: JSON.stringify(rooms, null, 2), contentType: "application/json" });
}

/** Each client counts two call members and lays the call out for one other. */
async function expectTwoWayCall(...clients: Cinny[]): Promise<void> {
    for (const client of clients) {
        await expect(client.liveBadge(2)).toBeVisible({ timeout: 60_000 });
        await expect(client.oneOnOne).toBeVisible({ timeout: 60_000 });
    }
}

test.describe("Cinny calls through the homeserver's LiveKit tokens", () => {
    test("a member answers a video call another member starts", async ({ browser }, testInfo) => {
        const alice = await registerUser("alice");
        const bob = await registerUser("bob");
        const roomName = `Call ${testInfo.testId.slice(0, 8)}`;
        const roomId = await createJoinedRoom(alice, [bob], roomName);

        const bobClient = await Cinny.login(browser, bob);
        await bobClient.openRoom(roomId, roomName);

        const aliceClient = await Cinny.login(browser, alice);
        await aliceClient.openRoom(roomId, roomName);
        await aliceClient.startVideoCall(roomName);

        await bobClient.answerIncomingCall();

        // Both clients count two members and show the other person, and the
        // SFU agrees.
        await expectTwoWayCall(aliceClient, bobClient);
        await expectPublishers(testInfo, 2, ["CAMERA", "MICROPHONE"]);

        await aliceClient.close();
        await bobClient.close();
    });

    test("a member joins a video call already in progress", async ({ browser }, testInfo) => {
        const alice = await registerUser("alice");
        const bob = await registerUser("bob");
        const roomName = `Call ${testInfo.testId.slice(0, 8)}`;
        const roomId = await createJoinedRoom(alice, [bob], roomName);

        const aliceClient = await Cinny.login(browser, alice);
        await aliceClient.openRoom(roomId, roomName);
        await aliceClient.startVideoCall(roomName);
        await expect(aliceClient.liveBadge(1)).toBeVisible({ timeout: 60_000 });
        await expectPublishers(testInfo, 1, ["CAMERA", "MICROPHONE"]);

        const bobClient = await Cinny.login(browser, bob);
        await bobClient.joinCallInRoom(roomId);

        // Cinny's call view joins with the camera off unless the user turns it
        // on, so the second member publishes a microphone only.
        await expectTwoWayCall(aliceClient, bobClient);
        await expectPublishers(testInfo, 2, ["MICROPHONE"]);

        await aliceClient.close();
        await bobClient.close();
    });
});
