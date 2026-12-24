"""Turn the access that a NetworkMatrix found into `allowFrom` lists."""

import datetime

LAST_APPLIED_ANNOTATION = "kubectl.kubernetes.io/last-applied-configuration"


class BaselineError(Exception):
    """The input can't be used to create a baseline."""


def matrix_baseline(objects: dict) -> tuple[dict, list[str]]:
    """
    Add the sources that reached a destination without being declared to its `allowFrom`.

    `objects` is a Kubernetes list with a NetworkMatrix and its ClusterPolicyReport. Returns a
    manifest of the matrix, and notes for the person who reviews it.

    Raises:
        BaselineError: If the report isn't about the current spec of the matrix.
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
        values = {k: v for k, v in matrix["metadata"].get(key, {}).items() if k != LAST_APPLIED_ANNOTATION}
        if values:
            metadata[key] = values
    manifest = {"apiVersion": matrix["apiVersion"], "kind": matrix["kind"], "metadata": metadata, "spec": spec}
    return manifest, notes


def _find(objects: dict, kind: str) -> dict:
    items = objects.get("items") if isinstance(objects, dict) else None
    found = [item for item in items or [] if item.get("kind") == kind]
    if len(found) != 1:
        raise BaselineError(f"The input must have one {kind}, but has {len(found)}")
    return found[0]


def _check_current(matrix: dict, report: dict):
    status = matrix.get("status", {})
    ready = next((c for c in status.get("conditions", []) if c["type"] == "Ready"), {})
    is_current = ready.get("observedGeneration") == matrix["metadata"].get("generation")
    last_round = status.get("lastRound")
    # With any other reason, the last round can be about an earlier spec
    has_finished = ready.get("reason") in ("RoundComplete", "SourcesFailed")
    if not last_round or not is_current or not has_finished:
        raise BaselineError("No round has finished for the current spec of the matrix yet")

    start = datetime.datetime.fromisoformat(last_round["startTime"])
    round_id = f"{int(start.timestamp())}-{last_round['specHash']}"
    if report["metadata"].get("annotations", {}).get("netchecks.io/round") != round_id:
        raise BaselineError("The report isn't about the last round of the matrix. Fetch both again")
