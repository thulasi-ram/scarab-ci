// The dogfooded API client — typed end-to-end against the generated OpenAPI
// schema. The UI eats the same API as every other client.
//
// This file is the barrel the app imports: the core lives in http.ts and each
// domain's calls in their own file beside it. Nothing inside api/ imports it.
export { api, rememberStepKeys, stepSegment, unauthenticated } from "./http";
export * from "./runs";
export * from "./streams";
export * from "./identity";
export * from "./connections";
export * from "./github-apps";
export * from "./environments";
export * from "./plugins";
export * from "./secrets";
export * from "./security";
export * from "./repairs";
