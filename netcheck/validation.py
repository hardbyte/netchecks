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


@dataclass(frozen=True)
class RuleEvaluation:
    """
    The result of applying a validation rule to the data of a check.

    `error` explains why the rule has no true or false answer. It never quotes the data, which can
    contain secrets, only keys that are written in the rule.
    """

    passed: bool
    error: str | None = None
    # The rule evaluated to something other than true or false
    not_boolean: bool = False


def validate_pattern(pattern):
    """
    Raises:
        NetcheckConfigError: If a validation pattern can't be parsed. The parser's error quotes the
            pattern, which can contain templated secrets, so it isn't included.
    """
    if not isinstance(pattern, str):
        raise NetcheckConfigError("The validation pattern must be a string")
    try:
        cel.compile(pattern)
    except ValueError:
        raise NetcheckConfigError("The validation pattern is not a valid CEL expression") from None


def evaluate_validation_rule(context: dict, validation_rule: str) -> RuleEvaluation:
    """Evaluate a valid pattern, keeping "the rule is false" apart from "the rule has no answer"."""
    try:
        result = evaluate_cel_with_context(context, validation_rule, strict=True)
    except (ValueError, RuntimeError, LookupError, TypeError, ArithmeticError) as e:
        return RuleEvaluation(False, _describe_evaluation_error(e, validation_rule))

    if not isinstance(result, bool):
        return RuleEvaluation(
            False, f"it must be true or false, but its result has type {type(result).__name__}", not_boolean=True
        )
    return RuleEvaluation(result)


def _describe_evaluation_error(error: Exception, validation_rule: str) -> str:
    match error:
        case KeyError(args=[str(key)]) if re.search(
            rf"""(['"]){re.escape(key)}\1|\.\s*{re.escape(key)}\b""", validation_rule
        ):
            return f"missing key '{key}'"
        case KeyError():
            # The key was computed, possibly from the data
            return "missing key"
        case RuntimeError():
            return "undefined variable or function, or a function call failed"
        case TypeError():
            return "an operator doesn't support these operand types"
        case _:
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
            raise ValueError(f"Invalid CEL expression: {e}") from e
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
