import { defineConfig, devices } from "@playwright/test";

// The runner (docker/rtc.sh) starts tuwunel and LiveKit as siblings on the
// tester's network and passes their addresses in. The client under test is a
// static build baked into the tester image, served from the tester's own
// loopback: http://localhost is a secure context, so the browser grants
// getUserMedia without TLS, and requests to the http homeserver are not
// mixed content.
const port = Number(process.env.SERVE_PORT ?? 8080);
const clientDir = process.env.CLIENT_DIR ?? "/rtc/cinny";
const outDir = process.env.RTC_OUT ?? "/rtc/out";

export default defineConfig({
    testDir: "./specs",
    outputDir: `${outDir}/test-results`,
    globalSetup: "./support/setup.ts",
    fullyParallel: false,
    workers: 1,
    retries: Number(process.env.RTC_RETRIES ?? 0),
    timeout: 120_000,
    expect: { timeout: 30_000 },
    reporter: [["list"], ["json", { outputFile: `${outDir}/results.json` }]],
    use: {
        ...devices["Desktop Chrome"],
        baseURL: `http://localhost:${port}`,
        permissions: ["camera", "microphone"],
        // The homeserver serves TLS under its server name with a test
        // certificate; the client discovers it over https after login.
        ignoreHTTPSErrors: true,
        launchOptions: {
            args: ["--use-fake-device-for-media-stream", "--use-fake-ui-for-media-stream"],
        },
        trace: "retain-on-failure",
        video: "retain-on-failure",
        screenshot: "only-on-failure",
    },
    webServer: {
        // serve.json in the client directory routes unknown paths to the
        // single-page app and keeps file URLs as they are; the default clean
        // URLs would redirect the embedded call widget's index.html into the
        // app's fallback.
        command: `npx serve -L -p ${port} ${clientDir}`,
        url: `http://localhost:${port}/config.json`,
        reuseExistingServer: false,
        timeout: 30_000,
    },
});
