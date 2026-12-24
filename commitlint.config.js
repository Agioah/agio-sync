/**
 * commitlint configuration: every commit message follows Conventional Commits, with the defaults of
 * `@commitlint/config-conventional`. Messages are written in English.
 *
 * The `commit-msg` hook in `lefthook.yml` runs commitlint against the message file.
 */
export default {
  extends: ["@commitlint/config-conventional"],
};
