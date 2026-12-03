import { writeFile } from "node:fs/promises";
import { join } from "node:path";

import { env } from "./env";

// Point the client at the homeserver under test by server name, so login and
// the session that follows discover it the way they would in production:
// https://<server_name>/.well-known/matrix/client.
export default async function globalSetup(): Promise<void> {
    const config = {
        defaultHomeserver: 0,
        homeserverList: [env.serverName],
        allowCustomHomeservers: false,
    };

    await writeFile(join(env.clientDir, "config.json"), JSON.stringify(config, null, 2));
}
