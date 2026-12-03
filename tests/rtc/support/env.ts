// Addresses and secrets the runner (docker/rtc.sh) hands the tester. Each
// value must reach the browser and the server alike, so they are network
// names on the run's private bridge, never loopback.
function required(name: string): string {
    const value = process.env[name];
    if (!value) {
        throw new Error(`${name} is unset; see docker/rtc.sh`);
    }
    return value;
}

export const env = {
    /** The server name users log in with; clients discover it over https. */
    get serverName(): string {
        return required("SERVER_NAME");
    },
    /** A direct client-server API address for the test's own setup calls. */
    get homeserverUrl(): string {
        return required("HOMESERVER_URL");
    },
    get livekitUrl(): string {
        return required("LIVEKIT_URL");
    },
    get livekitApiKey(): string {
        return required("LIVEKIT_API_KEY");
    },
    get livekitApiSecret(): string {
        return required("LIVEKIT_API_SECRET");
    },
    get registrationSharedSecret(): string {
        return required("REGISTRATION_SHARED_SECRET");
    },
    get clientDir(): string {
        return process.env.CLIENT_DIR ?? "/rtc/cinny";
    },
};
