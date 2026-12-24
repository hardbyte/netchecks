import base64
import json
import logging
import re
from dataclasses import dataclass

import yaml
from cel import cel

logger = logging.getLogger("netcheck.validation")

# cel warns when a custom function fails, and the text can quote its input, e.g. a secret passed to
# parse_yaml. The operator also expects nothing but JSON in the probe's output.
logging.getLogger("cel").setLevel(logging.ERROR)


class NetcheckConfigError(ValueError):
    """The check configuration is invalid. Messages must not contain resolved context values."""


class InvalidExpressionError(ValueError):
    """A CEL expression that can't be parsed."""


# cel reports a call with unsupported argument types, such as `data.error.contains('x')` when `error`
# is null, the same way as a function that doesn't exist. These names tell the two apart.
_CEL_FUNCTIONS = {
    "bytes",
    "contains",
    "double",
    "duration",
    "dyn",
    "endsWith",
    "getDate",
    "getDayOfMonth",
    "getDayOfWeek",
    "getDayOfYear",
    "getFullYear",
    "getHours",
    "getMilliseconds",
    "getMinutes",
    "getMonth",
    "getSeconds",
    "int",
    "matches",
    "size",
    "startsWith",
    "string",
    "timestamp",
    "uint",
}

_UNDEFINED_NAME = re.compile(r"Undefined variable or function: '(\w+)'")
_FAILED_FUNCTION = re.compile(r"Function '(\w+)' error:")
# The variable that a macro declares, e.g. `a` in `data.A.exists(a, a == '10.0.0.1')`
_MACRO_VARIABLE = re.compile(r"\.\s*(?:all|exists|exists_one|existsOne|map|filter)\s*\(\s*(\w+)\s*,")


@dataclass(frozen=True)
class RuleEvaluation:
    """
    The result of applying a validation rule to the data of a check.

    `error` explains why the rule has no true or false answer. It never quotes the data, which can
    contain secrets, only names and keys that are written in the rule.
    """

    passed: bool
    error: str | None = None
    # The rule evaluated to something other than true or false
    not_boolean: bool = False
    # The rule uses a name that doesn't exist, so it can't be evaluated whatever the check returned
    undefined_name: bool = False


def evaluate_validation_rule(context: dict, validation_rule: str) -> RuleEvaluation:
    """
    Evaluate a validation rule, keeping "the rule is false" apart from "the rule has no answer".

    Raises:
        InvalidExpressionError: If the rule can't be parsed.
    """
    try:
        result = evaluate_cel_with_context(context, validation_rule, strict=True)
    except InvalidExpressionError:
        raise
    except (ValueError, RuntimeError, LookupError, TypeError, ArithmeticError) as e:
        undefined = _find_undefined_name(e, context, validation_rule)
        if undefined is not None:
            return RuleEvaluation(False, f"undefined variable or function '{undefined}'", undefined_name=True)
        return RuleEvaluation(False, _describe_evaluation_error(e, validation_rule))

    if not isinstance(result, bool):
        return RuleEvaluation(
            False, f"it must be true or false, but its result has type {type(result).__name__}", not_boolean=True
        )
    return RuleEvaluation(result)


def _find_undefined_name(error: Exception, context: dict, validation_rule: str) -> str | None:
    # cel stops at the first error, so a missing key can hide an undefined variable later in the rule
    known = {*context, *_MACRO_VARIABLE.findall(validation_rule), "optional"}
    for name in cel.compile(validation_rule).variables():
        if name not in known:
            return name
    match = _UNDEFINED_NAME.match(str(error))
    if match and match.group(1) not in _CEL_FUNCTIONS:
        return match.group(1)
    return None


def _describe_evaluation_error(error: Exception, validation_rule: str) -> str:
    if isinstance(error, KeyError):
        # A key can be computed from the data, so only name one that is written in the rule
        key = error.args[0] if error.args else None
        if isinstance(key, str) and re.search(
            rf"""(['"]){re.escape(key)}\1|\.\s*{re.escape(key)}\b""", validation_rule
        ):
            return f"missing key '{key}'"
        return "missing key"
    if match := _FAILED_FUNCTION.match(str(error)):
        return f"function '{match.group(1)}' failed"
    if match := _UNDEFINED_NAME.match(str(error)):
        return f"function '{match.group(1)}' doesn't support these argument types"
    if isinstance(error, TypeError):
        return "an operator doesn't support these operand types"
    return type(error).__name__


def evaluate_cel_with_context(context: dict, validation_rule: str, strict: bool = False):
    """
    Evaluates a Common Expression Language (CEL) validation rule with a given context.

    This function compiles the CEL validation rule into an Abstract Syntax Tree (AST),
    creates a CEL program with additional functions (parse_json), sets up the context, and then
    evaluates the CEL expression. If the evaluation fails due to a missing key in the
    context, the function returns False.

    Args:
        context: A dictionary representing the context in which the validation rule
            is evaluated. The context should be in a format that can be converted to CEL.
        validation_rule: A CEL validation rule to be evaluated.
        strict: Raise evaluation errors (e.g. a missing key) instead of returning False.

    Returns:
        Any: The result of the CEL expression evaluation. If the evaluation fails due to a
            missing key in the context, the function returns False.

    Raises:
        ValueError: If the CEL expression is invalid.
    """
    functions = {
        "parse_json": lambda s: json.loads(s),
        "parse_yaml": lambda s: yaml.safe_load(s),
        "b64decode": lambda s: base64.b64decode(s).decode("utf-8"),
        "b64encode": lambda s: base64.b64encode(s.encode()).decode(),
    }
    env = cel.Context(
        variables=context,
        functions=functions,
    )

    # Evaluate the CEL expression
    try:
        result = cel.evaluate(validation_rule, env)
    except ValueError as e:
        error_msg = str(e)
        # Distinguish between parse errors (config bugs) and execution errors (validation failures)
        if "Failed to parse" in error_msg:
            # Parse/syntax errors indicate invalid CEL configuration - raise to surface
            logger.error(f"Invalid CEL expression syntax: {e}")
            raise InvalidExpressionError(f"Invalid CEL expression: {e}") from e
        else:
            # Execution errors (type mismatches, etc.) indicate validation failure
            # These can happen with valid expressions that fail at runtime
            if strict:
                raise
            logger.debug(f"CEL execution failed: {e}")
            return False
    except (RuntimeError, LookupError, TypeError) as e:
        # Runtime errors indicate validation failure rather than a bad rule:
        #   - RuntimeError: undefined variable or function
        #   - KeyError/LookupError: a referenced field is missing (e.g. `data['status-code']`
        #     after a probe failed before receiving a response) — cel >= 0.8 raises this
        #     instead of a RuntimeError
        #   - TypeError: no overload for the operand types (cel >= 0.8), e.g. `value > 100`
        #     where `value` is a string
        if strict:
            raise
        logger.debug(f"CEL evaluation failed: {e}")
        return False

    return result
