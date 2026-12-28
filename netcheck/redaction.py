"""Keep values that come from a Secret out of results, wherever a check repeats them.

Results are stored in a PolicyReport and in the logs of the probe pod. More people can usually read
those than the Secret that a rule takes a password or token from.
"""

import json
import re
from collections.abc import Iterator
from urllib.parse import quote, quote_plus, unquote

REDACTED = "REDACTED"

# Replacing shorter values would garble results without protecting anything
MIN_SECRET_LENGTH = 4

# Request headers that are credentials even if they are written in the rule
_CREDENTIAL_HEADERS = ("authorization", "proxy-authorization", "cookie")

# These say what was checked and how it went. The operator compares them, and none of them is free
# text that could repeat a secret, except for a host that the rule itself takes from one.
_KEPT_SPEC_FIELDS = ("type", "host", "port", "server", "source-ip", "timeout", "method")
_KEPT_DATA_FIELDS = ("outcome", "startTimestamp", "endTimestamp", "exception-type")


class RuleContext(dict):
    """The contexts that rules can use, along with the sensitive values that rules took from them."""

    def __init__(self):
        super().__init__()
        self.sensitive_names: set[str] = set()
        self.secrets: set[str] = set()

    def uses_sensitive(self, expression: str) -> bool:
        return any(re.search(rf"(?<![\w.]){re.escape(name)}\b", expression) for name in self.sensitive_names)

    def record(self, expression: str, value):
        """Remember the value of a template if it comes from a sensitive context."""
        if self.uses_sensitive(expression):
            self.secrets.update(_strings_in(value))


def _strings_in(value) -> Iterator[str]:
    if isinstance(value, dict):
        for item in value.values():
            yield from _strings_in(item)
    elif isinstance(value, list | tuple):
        for item in value:
            yield from _strings_in(item)
    elif isinstance(value, str):
        yield value
    elif isinstance(value, int | float) and not isinstance(value, bool):
        yield str(value)


def credentials_of_rule(rule: dict) -> set[str]:
    """The credentials that are part of a rule's own fields, such as the password in a URL."""
    found = set()
    for name, value in (rule.get("headers") or {}).items():
        if str(name).lower() in _CREDENTIAL_HEADERS:
            found.add(str(value))
            # Servers often repeat the token without its scheme
            found.add(str(value).rpartition(" ")[2])
    if isinstance(rule.get("url"), str):
        userinfo = _split_authority(rule["url"])[1]
        found |= _passwords_in(userinfo)
    if isinstance(rule.get("dsn"), str):
        dsn = rule["dsn"]
        if "://" in dsn:
            # The last @, because libpq misreads a password with an unescaped one and then quotes it
            found |= _passwords_in(dsn.partition("://")[2].rpartition("@")[0])
        for match in re.finditer(r"password\s*=\s*('(?:[^'\\]|\\.)*'|[^\s&]+)", dsn, re.IGNORECASE):
            found |= {match.group(1), match.group(1).strip("'"), unquote(match.group(1))}
    return found


def _passwords_in(userinfo: str) -> set[str]:
    password = userinfo.partition(":")[2]
    return {password, unquote(password), *re.split(r"[/@:?#]", password)}


def _split_authority(url: str) -> tuple[str, str, str, str]:
    """Split a URL into its scheme, user information, host with port, and the rest."""
    scheme, separator, rest = url.partition("://")
    if not separator:
        return "", "", "", url
    end = re.search(r"[/?#]|$", rest).start()
    userinfo, _, host = rest[:end].rpartition("@")
    path = rest[end:]
    if not userinfo and "@" in path and not re.fullmatch(r"(\[[^\]]*\]|[^:]*)(:\d*)?", host):
        # An unescaped slash in the password ended the host early
        more, _, path = path.rpartition("@")
        end = re.search(r"[/?#]|$", path).start()
        userinfo, host, path = host + more, path[:end], path[end:]
    return scheme, userinfo, host, path


class Redactor:
    """Removes known values from the text of results."""

    def __init__(self, secrets: set[str]):
        values = set()
        for secret in secrets:
            for value in (secret, secret.strip()):
                # As they appear in URLs and JSON documents
                values |= {value, quote(value), quote(value, safe=""), quote_plus(value), json.dumps(value)[1:-1]}
        self._values = sorted((v for v in values if len(v) >= MIN_SECRET_LENGTH), key=lambda v: (-len(v), v))
        self._pattern = re.compile("|".join(map(re.escape, self._values))) if self._values else None

    def redact(self, value):
        """Return a copy of a JSON value without the secrets."""
        if self._pattern is None:
            return value
        if isinstance(value, str):
            return self._pattern.sub(REDACTED, value)
        if isinstance(value, dict):
            return {self.redact(k): self.redact(v) for k, v in value.items()}
        if isinstance(value, list | tuple):
            return [self.redact(v) for v in value]
        return value

    def redact_url(self, url: str) -> str:
        """Keep the scheme, host and port of a URL, which say what was checked."""
        scheme, userinfo, host, rest = _split_authority(url)
        if not host:
            return self.redact(url)
        redacted = self.redact(rest)
        if len(rest) >= MIN_SECRET_LENGTH and any(rest in value for value in self._values):
            # The whole URL is a secret
            redacted = f"/{REDACTED}"
        return f"{scheme}://{f'{REDACTED}@' if userinfo else ''}{host}{redacted}"

    def redact_result(self, result: dict) -> dict:
        """Remove the secrets from the result of a check."""
        redacted = {}
        for key, value in result.items():
            if key in ("spec", "data"):
                kept = _KEPT_SPEC_FIELDS if key == "spec" else _KEPT_DATA_FIELDS
                value = {k: v if k in kept else self.redact(v) for k, v in value.items()}
            elif key != "status":
                value = self.redact(value)
            redacted[key] = value
        if isinstance(result["spec"].get("url"), str):
            redacted["spec"]["url"] = self.redact_url(result["spec"]["url"])
        return redacted
