---
"self-host": patch
---

The CLI no longer says "Database not found" when the API key is invalid. A
401 answer now says to run `self-host account use-key` with a current key,
and an answer that is not JSON names the status and content type and asks
you to check `api_base_url`.
