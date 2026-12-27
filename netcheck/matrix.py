"""Create a NetworkMatrix, show its results, and turn the access it found into `allowFrom` lists."""

import datetime
import hashlib
from collections import Counter

# They are about one object in the cluster and don't belong in a manifest
TRANSIENT_ANNOTATIONS = ("kubectl.kubernetes.io/last-applied-configuration", "netchecks.io/run-requested-at")

WORKLOAD_KINDS = ("Deployment", "StatefulSet", "DaemonSet")

# Limits of the CRD
MAX_SOURCES = 50
MAX_DESTINATIONS = 50
MAX_CELLS = 1000
MAX_SOURCE_NAME = 40
MAX_DESTINATION_NAME = 63


class MatrixError(Exception):
    """The input can't be used."""


def new_matrix(objects: dict, name: str, namespaces: list[str]) -> tuple[dict, list[str]]:
    """
    Create a NetworkMatrix that checks every Service from every workload.

    `objects` is a Kubernetes list of workloads and Services. Those in other namespaces than
    `namespaces` are left out, unless that is empty. Returns a manifest without any declared
    access, and notes for the person who reviews it.

    Raises:
        MatrixError: If there is nothing to check, or too much for one matrix.
    """
    items = [item for item in _items(objects) if not namespaces or item["metadata"].get("namespace") in namespaces]
    items.sort(key=lambda item: (item["metadata"].get("namespace", ""), item["metadata"]["name"]))
    notes = []

    workloads = []
    for item in items:
        if item["kind"] not in WORKLOAD_KINDS:
            continue
        if item["spec"]["template"]["spec"].get("hostNetwork"):
            notes.append(f"Left out {_describe(item)}, which uses the host's network")
            continue
        workloads.append(item)
    source_names = _unique_names([(w, w["kind"].lower()) for w in workloads], MAX_SOURCE_NAME)
    sources = [
        {
            "name": source_name,
            "namespace": workload["metadata"]["namespace"],
            "workloadRef": {"kind": workload["kind"], "name": workload["metadata"]["name"]},
        }
        for workload, source_name in zip(workloads, source_names)
    ]

    ports = []
    for service in items:
        if service["kind"] != "Service":
            continue
        tcp_ports = [port for port in service["spec"].get("ports", []) if port.get("protocol", "TCP") == "TCP"]
        if not tcp_ports:
            notes.append(f"Left out {_describe(service)}, which has no TCP port")
        for port in tcp_ports:
            number = port["port"]
            # The name of a headless Service resolves to its pods, which don't know its ports
            if service["spec"].get("clusterIP") == "None":
                number = port.get("targetPort", number)
                if not isinstance(number, int):
                    number = port["port"]
                    notes.append(f"Check the port of {_describe(service)}: use the one its pods listen on")
            suffix = str(port.get("name") or port["port"])
            ports.append((service, suffix, number))
    destination_names = _unique_names([(service, suffix) for service, suffix, _ in ports], MAX_DESTINATION_NAME)
    destinations = [
        {
            "name": destination_name,
            "tcp": {"host": f"{service['metadata']['name']}.{service['metadata']['namespace']}.svc", "port": number},
        }
        for (service, _, number), destination_name in zip(ports, destination_names)
    ]

    for found, description in ((sources, "workloads"), (destinations, "Services with a TCP port")):
        if not found:
            where = f" in {', '.join(namespaces)}" if namespaces else ""
            raise MatrixError(f"The input has no {description}{where}")
    if (
        len(sources) > MAX_SOURCES
        or len(destinations) > MAX_DESTINATIONS
        or len(sources) * len(destinations) > MAX_CELLS
    ):
        raise MatrixError(
            f"{len(sources)} sources and {len(destinations)} destinations are too many for one matrix. It can have "
            f"{MAX_SOURCES} of each and {MAX_CELLS} combinations. Choose fewer namespaces"
        )
    notes.append(f"{len(sources)} sources and {len(destinations)} destinations. Each round runs a pod for every source")
    manifest = {
        "apiVersion": "netchecks.io/v1alpha1",
        "kind": "NetworkMatrix",
        "metadata": {"name": name},
        "spec": {"sources": sources, "destinations": destinations},
    }
    return manifest, notes


def matrix_grid(objects: dict, width: int) -> list[list[tuple[str, str]]]:
    """
    Show a report with a row for each source and a column for each destination.

    Returns lines that consist of texts and the result that each is about, if any. The columns
    are numbered if their names don't fit in `width`.
    """
    report = _find(objects, "ClusterPolicyReport")
    results = report.get("results") or []
    cells = {(result["rule"], result["policy"]): result for result in results}
    # As in the matrix, since the operator writes them in that order
    sources = list(dict.fromkeys(result["rule"] for result in results))
    destinations = list(dict.fromkeys(result["policy"] for result in results))
    if not cells:
        raise MatrixError("The report has no results")

    lines = []
    round_id = report["metadata"].get("annotations", {}).get("netchecks.io/round", "")
    start = round_id.split("-")[0]
    if start.isdigit():
        time = datetime.datetime.fromtimestamp(int(start), datetime.UTC)
        lines += [[(f"Checks started at {time:%Y-%m-%d %H:%M} UTC", "")], []]

    def widths(headers):
        return [max(len(header), len("blocked")) for header in headers]

    first = max(len(source) for source in sources)
    headers = destinations
    if first + sum(2 + column for column in widths(headers)) > width:
        headers = [str(number) for number in range(1, len(destinations) + 1)]
        lines += [[(f"{header:>3}  {name}", "")] for header, name in zip(headers, destinations)]
        lines.append([])
    columns = widths(headers)
    columns[-1] = 0  # No spaces at the end of a line
    lines.append([(" " * first, ""), *((f"  {header:<{column}}", "") for header, column in zip(headers, columns))])
    for source in sources:
        line = [(f"{source:<{first}}", "")]
        for destination, column in zip(destinations, columns):
            result = cells.get((source, destination), {"result": ""})
            line.append((f"  {_cell_text(result):<{column}}", result["result"]))
        lines.append(line)

    problems = [result for result in results if result["result"] in ("fail", "error")]
    if problems:
        lines.append([])
    # A source without results has the same message for every destination
    count = Counter((result["rule"], result["message"]) for result in problems)
    for result in problems:
        key = (result["rule"], result["message"])
        times = count.pop(key, 0)
        if times:
            subject = result["rule"] if times > 1 else f"{result['rule']} to {result['policy']}"
            lines.append([(result["result"], result["result"]), (f" {subject}: {result['message']}", "")])
    return lines


def _cell_text(result: dict) -> str:
    outcome = result.get("properties", {}).get("outcome")
    # Nothing is declared about these, so what happened says more than the result
    if result["result"] in ("warn", "skip") and outcome:
        return "unclear" if outcome == "inconclusive" else outcome
    return result["result"]


def matrix_baseline(objects: dict) -> tuple[dict, list[str]]:
    """
    Add the sources that reached a destination without being declared to its `allowFrom`.

    `objects` is a Kubernetes list with a NetworkMatrix and its ClusterPolicyReport. Returns a
    manifest of the matrix, and notes for the person who reviews it.

    Raises:
        MatrixError: If the report isn't about the current spec of the matrix.
    """
    matrix = _find(objects, "NetworkMatrix")
    report = _find(objects, "ClusterPolicyReport")
    _check_current(matrix, report)

    reached: dict[str, set[str]] = {}
    without_result = set()
    for result in report.get("results") or []:
        if result["result"] == "warn":
            reached.setdefault(result["policy"], set()).add(result["rule"])
        elif result["result"] == "error" and not result.get("properties", {}).get("outcome"):
            without_result.add(result["rule"])

    spec = matrix["spec"]
    notes = []
    for destination in spec["destinations"]:
        name = destination["name"]
        # In the order of the sources, so that the result doesn't depend on the report
        added = [source["name"] for source in spec["sources"] if source["name"] in reached.get(name, ())]
        if not added:
            continue
        if destination.get("withoutControl"):
            notes.append(f"{name}: left alone because it has withoutControl, but reached by {', '.join(added)}")
            continue
        destination["allowFrom"] = [*destination.get("allowFrom", []), *added]
        notes.append(f"{name}: added {', '.join(added)}")
    if not notes:
        notes.append("There is no undeclared access to add")
    if without_result:
        notes.append(f"No results for {', '.join(sorted(without_result))}, so their access is missing")

    # The API server sorts the fields. It reads better with the name first.
    spec["destinations"] = [{"name": d["name"], **d} for d in spec["destinations"]]
    metadata = {"name": matrix["metadata"]["name"]}
    for key in ("labels", "annotations"):
        values = {k: v for k, v in matrix["metadata"].get(key, {}).items() if k not in TRANSIENT_ANNOTATIONS}
        if values:
            metadata[key] = values
    manifest = {"apiVersion": matrix["apiVersion"], "kind": matrix["kind"], "metadata": metadata, "spec": spec}
    return manifest, notes


def _items(objects: dict) -> list[dict]:
    """The items of a Kubernetes list, or a single object."""
    if not isinstance(objects, dict):
        return []
    return [objects] if "metadata" in objects and "items" not in objects else objects.get("items") or []


def _find(objects: dict, kind: str) -> dict:
    found = [item for item in _items(objects) if item.get("kind") == kind]
    if len(found) != 1:
        raise MatrixError(f"The input must have one {kind}, but has {len(found)}")
    return found[0]


def _describe(item: dict) -> str:
    return f"{item['kind']} {item['metadata']['namespace']}/{item['metadata']['name']}"


def _unique_names(items: list[tuple[dict, str]], max_length: int) -> list[str]:
    """
    Names for objects in a matrix, no longer than it takes to tell them apart.

    Each object comes with a suffix that can be used for that, such as the name of a port.
    """
    candidates = []
    for item, suffix in items:
        name = item["metadata"]["name"].replace(".", "-")
        full_name = f"{item['metadata']['namespace']}-{name}"
        candidates.append([name, f"{name}-{suffix}", full_name, f"{full_name}-{suffix}"])
    counts = Counter(name for names in candidates for name in set(names))

    chosen = []
    for (item, _), names in zip(items, candidates):
        usable = (name for name in names if counts[name] == 1 and len(name) <= max_length)
        # Names of different kinds of workloads can be the same
        digest = hashlib.sha256(f"{item['kind']} {names[-1]}".encode()).hexdigest()[:8]
        shortened = f"{names[0][: max_length - 9].rstrip('-')}-{digest}"
        chosen.append(next(usable, shortened))
    return chosen


def _check_current(matrix: dict, report: dict):
    status = matrix.get("status", {})
    ready = next((c for c in status.get("conditions", []) if c["type"] == "Ready"), {})
    is_current = ready.get("observedGeneration") == matrix["metadata"].get("generation")
    last_round = status.get("lastRound")
    # With any other reason, the last round can be about an earlier spec
    has_finished = ready.get("reason") in ("RoundComplete", "SourcesFailed")
    if not last_round or not is_current or not has_finished:
        raise MatrixError("No round has finished for the current spec of the matrix yet")

    start = datetime.datetime.fromisoformat(last_round["startTime"])
    round_id = f"{int(start.timestamp())}-{last_round['specHash']}"
    if report["metadata"].get("annotations", {}).get("netchecks.io/round") != round_id:
        raise MatrixError("The report isn't about the last round of the matrix. Fetch both again")
