import json
import logging
import os
import re

from netcheck.redaction import RuleContext
from netcheck.validation import NetcheckConfigError, evaluate_cel_with_context

logger = logging.getLogger("netcheck.context")

# Regular expression to match and capture the content inside '{{' and '}}'
TEMPLATE_REGEX = re.compile(r"\{\{(.*?)\}\}")
# JSON bodies also accept templates that span lines, which would otherwise be sent as literal text
JSON_TEMPLATE_REGEX = re.compile(TEMPLATE_REGEX.pattern, re.DOTALL)


def evaluate_template(template: str, context: dict) -> str:
    """
    Evaluate a template string e.g. `contextname.key` and return the result of evaluating
    with CEL.

    Args:
        template (str): The template string to be evaluated.
        context (Dict): The context dictionary used for evaluation.

    Returns:
        str: The evaluated result converted to string.
    """
    value = evaluate_cel_with_context(context, template)
    if isinstance(context, RuleContext):
        context.record(template, value)
    return str(value)


def replace_template_in_string(s: str, evaluation_context: dict) -> str:
    """
    Replace all templates in a given string using the provided evaluation context.

    Args:
        s (str): The input string that may contain templates.
        evaluation_context (Dict): The context dictionary used for evaluation.

    Returns:
        str: The input string with all templates replaced by the output of the evaluate_template function.

    """
    # Extract the group from the regex match and pass to `evaluate_template`.
    return TEMPLATE_REGEX.sub(lambda m: evaluate_template(m.group(1).strip(), evaluation_context), s)


def replace_template(original: dict, evaluation_context: dict):
    """
    Recursively replace all templates in the keys and values of a dictionary
    using the provided evaluation context.

    Args:
        original (Dict): The input dictionary that may contain templates in keys and/or values.
        evaluation_context (Dict): The context dictionary used for evaluation.

    Returns:
        Dict: A new dictionary with all templates in keys and values replaced by the output of the evaluate_template function.
    """
    result = {}
    for k, v in original.items():
        if isinstance(v, dict):
            v = replace_template(v, evaluation_context)
        elif isinstance(v, list):
            for i in range(len(v)):
                if isinstance(v[i], dict):
                    v[i] = replace_template(v[i], evaluation_context)
                elif isinstance(v[i], str) and TEMPLATE_REGEX.search(v[i]):
                    v[i] = replace_template_in_string(v[i], evaluation_context)
        elif isinstance(v, str) and TEMPLATE_REGEX.search(v):
            v = replace_template_in_string(v, evaluation_context)

        if isinstance(k, str) and TEMPLATE_REGEX.search(k):
            k = replace_template_in_string(k, evaluation_context)

        result[k] = v

    return result


def _evaluate_json_template(template: str, evaluation_context: dict):
    try:
        value = evaluate_cel_with_context(evaluation_context, template, strict=True)
    except (ValueError, RuntimeError, LookupError, TypeError, ArithmeticError):
        # The underlying error can quote context values, so report only the expression.
        raise NetcheckConfigError(f"Could not evaluate template '{{{{ {template} }}}}' in a JSON request body") from None
    if isinstance(evaluation_context, RuleContext):
        evaluation_context.record(template, value)
    return value


def _interpolate_json_templates(s: str, evaluation_context: dict) -> str:
    def render(match: re.Match) -> str:
        value = _evaluate_json_template(match.group(1).strip(), evaluation_context)
        if isinstance(value, str):
            return value
        try:
            return json.dumps(value, ensure_ascii=False)
        except TypeError:
            # Such as a CEL timestamp, which has no JSON form
            return str(value)

    return JSON_TEMPLATE_REGEX.sub(render, s)


def _replace_json_string(s: str, evaluation_context: dict):
    matches = list(JSON_TEMPLATE_REGEX.finditer(s))
    if len(matches) == 1 and matches[0].group(0) == s:
        return _evaluate_json_template(matches[0].group(1).strip(), evaluation_context)
    return _interpolate_json_templates(s, evaluation_context)


def replace_json_template(value, evaluation_context: dict):
    """
    Return a copy of a JSON value with all templates replaced, at any depth.

    Unlike `replace_template`, a string that is exactly one template keeps the type of its result,
    so `"{{ ctx.count }}"` becomes a number. Templates embedded in a longer string, or used in
    object keys, are inserted as text, with values other than strings formatted as JSON.

    Raises:
        NetcheckConfigError: If a template can't be evaluated, e.g. because a context key is missing.
    """
    if isinstance(value, dict):
        return {
            _interpolate_json_templates(k, evaluation_context): replace_json_template(v, evaluation_context)
            for k, v in value.items()
        }
    if isinstance(value, list):
        return [replace_json_template(v, evaluation_context) for v in value]
    if isinstance(value, str):
        return _replace_json_string(value, evaluation_context)
    return value


class LazyFileLoadingDict(dict):
    def __init__(self, directory, *args, **kwargs):
        self.directory = directory
        super().__init__(*args, **kwargs)
        # Pre-populate the dictionary with keys for each file in the directory
        # Skip Kubernetes ConfigMap metadata files (symlinks starting with '..')
        for filename in os.listdir(directory):
            # Skip hidden files and Kubernetes ConfigMap symlinks (..data, ..2025_*, etc.)
            if filename.startswith('.'):
                continue
            # We'll use None as a placeholder for the file contents
            self[filename] = None

    def __getitem__(self, key):
        # Prevent path traversal attacks by checking if key contains path separators
        if os.path.sep in key or (os.altsep and os.altsep in key) or key.startswith('.'):
            raise KeyError(f"Invalid key: {key}. Path separators and relative paths are not allowed.")

        filepath = os.path.join(self.directory, key)

        # Additional safety check: ensure the resolved path is within the directory
        try:
            filepath = os.path.realpath(filepath)
            directory = os.path.realpath(self.directory)
            if not filepath.startswith(directory + os.path.sep):
                raise KeyError(f"Path traversal detected: {key}")
        except (OSError, ValueError) as e:
            raise KeyError(f"Invalid path: {key}") from e

        if super().__getitem__(key) is None and os.path.isfile(filepath):
            # If the value is None (our placeholder), replace it with the actual file contents
            with open(filepath, "rt") as f:
                self[key] = f.read()
        return super().__getitem__(key)

    def items(self):
        # Override items() to call __getitem__ for each key
        return [(key, self[key]) for key in self]
