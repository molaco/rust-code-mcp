"""Static pathlib parents[N] rebasing for file_mv; never executes input code.

stdin is source; argv is OLD NEW DONE followed by move pairs. Output is byte
offsets and replacement indices, tab separated. Only expressions rooted in
Path(__file__) (including simple top-level aliases) are evaluated.
"""
import ast
from pathlib import Path
import sys


def plan(source, old, new, done, pairs):
    tree = ast.parse(source)
    aliases = {}
    parents = {child: node for node in ast.walk(tree) for child in ast.iter_child_nodes(node)}

    def mapped(path):
        for before, after in pairs:
            if path == before or before in path.parents:
                return after / path.relative_to(before)
        return path

    def evaluate(node, file):
        if isinstance(node, ast.Name):
            if node.id == "__file__":
                return file
            return evaluate(aliases[node.id], file)
        if isinstance(node, ast.Call):
            if isinstance(node.func, ast.Name) and node.func.id == "Path" and len(node.args) == 1:
                return evaluate(node.args[0], file)
            if isinstance(node.func, ast.Attribute) and node.func.attr in ("resolve", "absolute") and not node.args:
                return evaluate(node.func.value, file)
        if isinstance(node, ast.Attribute) and node.attr == "parent":
            return evaluate(node.value, file).parent
        if isinstance(node, ast.Subscript) and isinstance(node.value, ast.Attribute) and node.value.attr == "parents":
            return evaluate(node.value.value, file).parents[ast.literal_eval(node.slice)]
        if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Div):
            return evaluate(node.left, file) / ast.literal_eval(node.right)
        raise ValueError("dynamic pathlib expression")

    def offset(node, end=False):
        line = node.end_lineno if end else node.lineno
        col = node.end_col_offset if end else node.col_offset
        return sum(len(s.encode()) for s in source.splitlines(keepends=True)[:line - 1]) + col

    edits = []
    for statement in tree.body:
        for node in ast.walk(statement):
            if not (isinstance(node, ast.Subscript) and isinstance(node.value, ast.Attribute)
                    and node.value.attr == "parents"):
                continue
            try:
                index = ast.literal_eval(node.slice)
                if type(index) is not int or index < 0:
                    raise ValueError("nonconstant or negative index")
                outer = node
                while isinstance(parents.get(outer), ast.BinOp) and parents[outer].left is outer:
                    outer = parents[outer]
                # A suffix distinguishes an already repaired path from an
                # accidentally existing ancestor of the new file.
                if outer is node:
                    raise ValueError("parents without a literal path suffix")
                if done and evaluate(outer, new).exists():
                    continue
                target = evaluate(outer, old)
                if not target.exists() and not mapped(target).exists():
                    raise ValueError("path names nothing before the move")
                ancestor = mapped(evaluate(node, old))
                base = evaluate(node.value.value, new)
                replacement = list(base.parents).index(ancestor)
                if replacement != index:
                    edits.append((offset(node.slice), offset(node.slice, True), str(replacement)))
            except (ValueError, KeyError, IndexError, TypeError, RecursionError):
                if old != new:
                    print(f"UNRESOLVED pathlib parents at line {node.lineno}", file=sys.stderr)
        if isinstance(statement, ast.Assign) and len(statement.targets) == 1 and isinstance(statement.targets[0], ast.Name):
            aliases[statement.targets[0].id] = statement.value
    return edits


if __name__ == "__main__":
    old, new, done, *moves = sys.argv[1:]
    pairs = [(Path(a), Path(b)) for a, b in zip(moves[::2], moves[1::2])]
    try:
        for edit in plan(sys.stdin.read(), Path(old), Path(new), done == "true", pairs):
            print(*edit, sep="\t")
    except SyntaxError as error:
        print(f"UNRESOLVED Python syntax: {error}", file=sys.stderr)
