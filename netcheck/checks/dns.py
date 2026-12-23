import datetime
import logging

import dns.message
import dns.rcode
import dns.resolver
from dns.exception import Timeout

from netcheck.checks.outcome import Outcome

logger = logging.getLogger("netcheck.dns")


DEFAULT_DNS_VALIDATION_RULE = """
data['response-code'] == 'NOERROR' &&
size(data['A']) >= 1 && 
(timestamp(data['endTimestamp']) - timestamp(data['startTimestamp']) < duration('10s'))
"""


def _every_nameserver_refused(error: dns.resolver.NoNameservers) -> bool:
    """Whether every nameserver that answered the query refused it.

    `NoNameservers` keeps one entry per attempt in `kwargs["errors"]`, and the shape of an
    entry changed between dnspython releases, so the response is found by type rather than
    by position. Entries without a response, such as an I/O error, leave it unanswered.
    """
    responses = []
    for entry in (error.kwargs or {}).get("errors") or []:
        if isinstance(entry, tuple):
            responses.extend(item for item in entry if isinstance(item, dns.message.Message))
    return bool(responses) and all(response.rcode() == dns.rcode.REFUSED for response in responses)


def get_A_records_by_dns_lookup(
    target, nameserver=None, timeout=60, source_ip: str | None = None
):
    # We always reset the default dns resolver
    dns.resolver.reset_default_resolver()
    resolver = dns.resolver.get_default_resolver()

    result = {}

    if nameserver is not None:
        resolver.nameservers = [nameserver]

    # this resolver can also be used with the default nameserver
    # search=True is required to use the OS search path!
    # E.g. `kubernetes` -> `kubernetes.default.svc.cluster.local`
    try:
        answer = resolver.resolve(
            target, "A", lifetime=timeout, search=True, source=source_ip
        )

        # canonical name of the target
        result["canonical_name"] = answer.canonical_name.to_text()
        # answer.expiration is the TTL as a float timestamp
        result["expiration"] = answer.expiration

        # str(answer.response) is the raw DNS response
        result["response"] = str(answer.response)

        result["A"] = []
        for IPval in answer:
            result["A"].append(IPval.to_text())
        result["response-code"] = "NOERROR"
        result["outcome"] = Outcome.reached
    except Timeout:
        # A policy that drops DNS traffic and a nameserver that is down look the
        # same from here, so a timeout is treated as blocked, the way tcp does.
        # Pair an `expected: fail` lookup with an `expected: pass` lookup against
        # the same server when the difference matters.
        result["response-code"] = "TIMEOUT"
        result["outcome"] = Outcome.blocked
    except dns.resolver.NXDOMAIN:
        # The server answered that the name does not exist, so the lookup failed, which is
        # what an `expected: fail` rule asserts about a hostname. A resolver that filters
        # the name answers the same way, and the two cannot be told apart from here.
        result["response-code"] = "NXDOMAIN"
        result["outcome"] = Outcome.blocked
    except dns.exception.DNSException as e:
        result["response-code"] = "DNSERROR"
        result["exception-type"] = e.__class__.__name__
        result["exception"] = str(e)
        # A server that refuses the query answered it, but a refusal is a deliberate policy
        # response, which is what an `expected: fail` rule is looking for, so it counts as
        # blocked. Anything else (SERVFAIL, a malformed reply) says nothing about the path.
        # Match the response code, not the exception text: the text quotes the name, so a
        # SERVFAIL for REFUSED.example.com would otherwise look like a refusal.
        if isinstance(e, dns.resolver.NoNameservers) and _every_nameserver_refused(e):
            result["outcome"] = Outcome.blocked
        else:
            result["outcome"] = Outcome.inconclusive

    return result


def dns_lookup_check(host, server, timeout=10, source_ip: str | None = None):
    test_spec = {
        "type": "dns",
        "nameserver": server,
        "host": host,
        "timeout": timeout,
    }
    if source_ip is not None:
        test_spec["source-ip"] = source_ip
    startTimestamp = datetime.datetime.now(datetime.UTC).isoformat()

    try:
        result_data = get_A_records_by_dns_lookup(
            host, nameserver=server, timeout=timeout, source_ip=source_ip
        )

    except Exception as e:
        logger.info(f"Unexpected exception:\n\n{e}")
        raise

    result_data["startTimestamp"] = startTimestamp
    result_data["endTimestamp"] = datetime.datetime.now(datetime.UTC).isoformat()

    output = {"spec": test_spec, "data": result_data}
    return output
