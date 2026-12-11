"use client";
// Page visits and uncaught errors on the marketing pages, sent to PostHog.
// Only the GitHub Pages build sets the token and host
// (.github/workflows/pages.yml), so a person's own daemon, and any build
// without them, serves the site with none of this. The browser client
// (/app/), the pill, the phone app (/phone/) and the account page never
// mount it: the product itself still sends no telemetry.
//
// The SDK is bundled from npm in its no-external build and never downloads
// script from PostHog at runtime. The phone app keeps its sealed keys in
// this origin's storage, so the site must not run script it did not ship.
import { useEffect } from "react";

const TOKEN = process.env.NEXT_PUBLIC_POSTHOG_PROJECT_TOKEN;
const HOST = process.env.NEXT_PUBLIC_POSTHOG_HOST;

export function Analytics() {
  useEffect(() => {
    if (!TOKEN || !HOST) return;
    const token = TOKEN;
    const host = HOST;
    let cancelled = false;
    void Promise.all([
      import("posthog-js/dist/module.no-external"),
      import("posthog-js/dist/exception-autocapture"),
    ]).then(([{ default: posthog }]) => {
      if (cancelled || posthog.__loaded) return;
      posthog.init(token, {
        api_host: host,
        defaults: "2026-08-30",
        capture_exceptions: true,
        disable_external_dependency_loading: true,
        disable_session_recording: true,
        disable_surveys: true,
        persistence: "localStorage",
        person_profiles: "identified_only",
        respect_dnt: true,
      });
    });
    return () => {
      cancelled = true;
    };
  }, []);
  return null;
}
