import pkg from "../package.json";

/** The version the frontend shows; package.json is bumped together with Cargo.toml. */
export const APP_VERSION: string = pkg.version;
