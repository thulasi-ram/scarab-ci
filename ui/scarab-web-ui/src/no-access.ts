// What a page says to someone who may not read what it shows: which role is
// missing, and the handle an admin types to give it. Without Solid, so it runs
// under the node test tier.

/** What the page could not show. Nothing: the dashboard. */
export type Refused =
  | { kind: "nothing" }
  | { kind: "org"; org: string }
  | { kind: "repo"; org: string; repo: string }
  | { kind: "run" };

export interface NoAccessText {
  title: string;
  text: string;
  /** The handle to pass on; `null` while it is not known. */
  handle: string | null;
}

/** The text for `refused`, for the person `who` (`GET /v1/me`). */
export function noAccessText(
  refused: Refused,
  who: { handle: string; no_role: boolean } | undefined,
): NoAccessText {
  const handle = who?.handle || null;
  const ask = (by: string) => `Ask ${by} to give you one. They need your handle.`;
  // Said on every page: with no role at all, a role in this one place is not
  // the only thing that is missing.
  if (who?.no_role || refused.kind === "nothing") {
    return {
      title: "You have no role yet",
      text: `You are signed in, and can read nothing until somebody gives you a role. ${ask("an Admin of your organization, or an owner of this server,")}`,
      handle,
    };
  }
  switch (refused.kind) {
    case "org":
      return {
        title: `You have no role on ${refused.org}`,
        text: `Or there is no such organization here. The dashboard lists the repositories you can read. ${ask(`an Admin of ${refused.org}`)}`,
        handle,
      };
    case "repo":
      return {
        title: `You cannot read ${refused.org}/${refused.repo}`,
        text: `You have no role there, or there is no such repository. ${ask(`an Admin of ${refused.org}`)}`,
        handle,
      };
    case "run":
      return {
        title: "You cannot read this Run",
        text: `You have no role in its repository, or there is no such Run. ${ask("an Admin of the repository's organization")}`,
        handle,
      };
  }
}
