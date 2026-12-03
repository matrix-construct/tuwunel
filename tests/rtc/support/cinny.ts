import { expect, type Browser, type BrowserContext, type FrameLocator, type Locator, type Page } from "@playwright/test";

import { type User } from "./homeserver";

/**
 * Cinny as a user drives it. Cinny labels its icon buttons only through
 * hover tooltips, so the call button is found by its tooltip text rather
 * than by position in the header.
 */
export class Cinny {
    private constructor(
        public readonly context: BrowserContext,
        public readonly page: Page,
        public readonly user: User,
    ) {}

    static async login(browser: Browser, user: User): Promise<Cinny> {
        const context = await browser.newContext();
        const page = await context.newPage();
        const cinny = new Cinny(context, page, user);

        await page.goto("/");
        await page.locator('input[name="usernameInput"]').fill(user.localpart);
        await page.locator('input[name="passwordInput"]').fill(user.password);
        await page.getByRole("button", { name: "Login", exact: true }).click();
        await page.waitForURL(/\/home\//, { timeout: 60_000 });

        return cinny;
    }

    async openRoom(roomId: string, roomName: string): Promise<void> {
        await this.page.goto(`/home/${encodeURIComponent(roomId)}/`);
        await expect(this.roomHeader(roomName)).toBeVisible();
    }

    roomHeader(roomName: string): Locator {
        return this.page.locator("header").filter({ hasText: roomName });
    }

    /**
     * The header button whose tooltip reads "Call". Cinny renders it only
     * when it judges the homeserver to support calls, so its absence is the
     * "Your homeserver does not support calling" state.
     */
    async callButton(roomName: string): Promise<Locator | undefined> {
        const buttons = this.roomHeader(roomName).getByRole("button");
        const tooltip = this.page.getByRole("tooltip");

        for (const button of await buttons.all()) {
            await button.hover();
            const shown = await tooltip
                .first()
                .textContent({ timeout: 2_000 })
                .catch(() => undefined);

            if (shown?.trim() === "Call") {
                return button;
            }
        }

        return undefined;
    }

    async startVideoCall(roomName: string): Promise<void> {
        const button = await this.callButton(roomName);
        expect(button, "Cinny shows no call button in the room header").toBeDefined();

        await button!.click();
        await this.page.getByRole("button", { name: "Video", exact: true }).click();
    }

    /** Answers the incoming-call prompt Cinny raises for a call notification. */
    async answerIncomingCall(): Promise<void> {
        await expect(this.page.getByText("Incoming Call")).toBeVisible({ timeout: 60_000 });
        await this.page.getByRole("button", { name: "Answer", exact: true }).click();
    }

    /**
     * Joins the call in progress in a room, from the call view Cinny shows in
     * place of the timeline. The incoming-call prompt for the same call, if
     * Cinny raises it meanwhile, is set aside first, since it covers the view.
     */
    async joinCallInRoom(roomId: string): Promise<void> {
        await this.page.addLocatorHandler(this.page.getByText("Incoming Call", { exact: true }), async () => {
            await this.page.getByRole("button", { name: "Ignore", exact: true }).click();
        });

        await this.page.goto(`/home/${encodeURIComponent(roomId)}/`);
        await this.page.getByRole("button", { name: "Join", exact: true }).click({ timeout: 60_000 });
    }

    /** The embedded Element Call widget. */
    get call(): FrameLocator {
        return this.page.frameLocator('iframe[title="Call Embed"]');
    }

    /**
     * Element Call's layout for a call with exactly one other participant.
     * Tiles are no head count: a lone caller has a spotlight tile and a small
     * one of their own, and the other person's tile in this layout carries no
     * name tag.
     */
    get oneOnOne(): Locator {
        return this.call.locator('[data-layout^="one-on-one"]');
    }

    /** Cinny's own count of the room's call members, shown in the room list. */
    liveBadge(count: number): Locator {
        return this.page.getByText(`${count} Live`, { exact: true });
    }

    async close(): Promise<void> {
        await this.context.close();
    }
}
