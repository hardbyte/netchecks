import base64
import json
import logging

import yaml
from cel import cel

logger = logging.getLogger("netcheck.validation")

# cel warns when a custom function fails, and the text can quote its input, e.g. a secret passed to
# parse_yaml. The operator also expects nothing but JSON in the probe's output.
logging.getLogger("cel").setLevel(logging.ERROR)


class NetcheckConfigError(ValueError):
    """The check configuration is invalid. Messages must not contain resolved context values."""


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
