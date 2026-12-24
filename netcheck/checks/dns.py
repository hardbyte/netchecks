import datetime
import logging

import dns.rcode
import dns.resolver
from dns.exception import Timeout

from netcheck.checks.outcome import Outcome, classify_connect_error

logger = logging.getLogger("netcheck.dns")


DEFAULT_DNS_VALIDATION_RULE = """
data['response-code'] == 'NOERROR' &&
size(data['A']) >= 1 && 
(timestamp(data['endTimestamp']) - timestamp(data['startTimestamp']) < duration('10s'))
"""


def _classify_dns_failure(error: dns.exception.DNSException) -> Outcome:
    """Classify a lookup that ended without an answer, from what each nameserver did.

    A refusal is a policy decision by the nameserver, so it counts as blocked. The lookup is only
    blocked if every attempt was: one nameserver that answers SERVFAIL shows that DNS traffic gets
    through, even if another times out.
    """
    if not isinstance(error, Timeout | dns.resolver.NoNameservers):
        return Outcome.inconclusive

    # Read the response codes rather than the text of the error, which quotes the hostname
    outcomes = []
    for _, _, _, attempt_error, response in (error.kwargs or {}).get("errors") or []:
        if response is not None:
            refused = response.rcode() == dns.rcode.REFUSED
            outcomes.append(Outcome.blocked if refused else Outcome.inconclusive)
        elif isinstance(attempt_error, Timeout):
            outcomes.append(Outcome.blocked)
        elif isinstance(attempt_error, OSError):
            outcomes.append(classify_connect_error(attempt_error))
        else:
            outcomes.append(Outcome.inconclusive)

    if not outcomes:
        return Outcome.blocked if isinstance(error, Timeout) else Outcome.inconclusive
    return Outcome.blocked if all(o == Outcome.blocked for o in outcomes) else Outcome.inconclusive


def get_A_records_by_dns_lookup(target, nameserver=None, timeout=60, source_ip: str | None = None):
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
        answer = resolver.resolve(target, "A", lifetime=timeout, search=True, source=source_ip)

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
        result["outcome"] = Outcome.reached.value
    except Timeout as e:
        # A policy that drops the query and a nameserver that is down look the same from here
        result["response-code"] = "TIMEOUT"
        result["outcome"] = _classify_dns_failure(e).value
    except dns.resolver.NXDOMAIN:
        # A resolver that filters a name can answer that it doesn't exist, which can't be told
        # apart from a name that really doesn't, so both count as blocked.
        result["response-code"] = "NXDOMAIN"
        result["outcome"] = Outcome.blocked.value
    except dns.exception.DNSException as e:
        result["response-code"] = "DNSERROR"
        result["exception-type"] = e.__class__.__name__
        result["exception"] = str(e)
        result["outcome"] = _classify_dns_failure(e).value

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
        result_data = get_A_records_by_dns_lookup(host, nameserver=server, timeout=timeout, source_ip=source_ip)

    except Exception as e:
        logger.info(f"Unexpected exception:\n\n{e}")
        raise

    result_data["startTimestamp"] = startTimestamp
    result_data["endTimestamp"] = datetime.datetime.now(datetime.UTC).isoformat()

    output = {"spec": test_spec, "data": result_data}
    return output
