---
"self-host": minor
---

Git builds now inject `SELF_HOST_GIT_COMMIT`, `SELF_HOST_GIT_BRANCH`, and `SELF_HOST_GIT_TAG` automatically while keeping `.git` removed from the build context. Container and Compose builds receive them as build arguments, and native Git builds receive them as build environment variables. `SELF_HOST_GIT_BRANCH` and `SELF_HOST_GIT_TAG` are omitted when the selected ref does not resolve to a branch or exact tag, and user-supplied build arguments, Compose `build.args`, or Application Variables always override the injected values.
