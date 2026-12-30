"""Koda's local Python launcher. Structured records use a separate line prefix."""
import json
import os
import reprlib
import runpy
import sys
import unittest

source, mode, points, *args = sys.argv[1:]
sys.argv = [source, *args]
sys.path[:0] = [os.path.dirname(source), os.getcwd()]
breaks = set(json.loads(points))
action = "continue" if breaks else "step"
depth = 0


def emit(text, line=None, pause=False):
    record = json.dumps([str(text)[:1200], line, pause], ensure_ascii=True)
    print("\n@koda " + record, file=sys.__stdout__, flush=True)


def trace(frame, event, arg):
    global action, depth, breaks
    if frame.f_code.co_filename != source:
        return None
    if event != "line":
        return trace
    stack = []
    cursor = frame
    while cursor:
        if cursor.f_code.co_filename == source:
            stack.append((cursor.f_code.co_name, cursor.f_lineno))
        cursor = cursor.f_back
    if frame.f_lineno not in breaks:
        if action == "continue" or (action == "next" and len(stack) > depth):
            return trace
        if action == "out" and len(stack) >= depth:
            return trace
    depth = len(stack)
    for name, line in stack[:12]:
        emit(f"Stack  {name} : {line}", line)
    shown = 0
    for name, value in tuple(frame.f_locals.items()):
        if name.startswith("__"):
            continue
        emit(f"Local  {name} = {reprlib.repr(value)}")
        shown += 1
        if shown == 24:
            break
    emit(f"Paused  {os.path.basename(source)} : {frame.f_lineno}", frame.f_lineno, True)
    message = sys.__stdin__.readline()
    if not message:
        raise SystemExit(1)
    action, points = json.loads(message)
    breaks = set(points)
    return trace


class Results(unittest.TextTestResult):
    def record(self, test, state):
        method = getattr(test, getattr(test, "_testMethodName", ""), None)
        code = getattr(method, "__code__", None)
        line = code.co_firstlineno if code and code.co_filename == source else None
        emit(state + "  " + test.id(), line)

    def addSuccess(self, test):
        self.record(test, "PASS")
        super().addSuccess(test)

    def addFailure(self, test, err):
        self.record(test, "FAIL")
        super().addFailure(test, err)

    def addError(self, test, err):
        self.record(test, "ERROR")
        super().addError(test, err)

    def addSkip(self, test, reason):
        self.record(test, "SKIP")
        super().addSkip(test, reason)


if mode == "Test":
    import importlib.util
    spec = importlib.util.spec_from_file_location("koda_test", source)
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    suite = unittest.defaultTestLoader.loadTestsFromModule(module)
    results = unittest.TextTestRunner(resultclass=Results).run(suite)
    raise SystemExit(0 if results.wasSuccessful() and results.testsRun else 1)
if mode == "Debug":
    sys.settrace(trace)
runpy.run_path(source, run_name="__main__")
