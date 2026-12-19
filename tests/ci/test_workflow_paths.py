"""容器 job 的 artifact 路径约束：upload-artifact / download-artifact 的多行 path 只有第一行会换算成容器内路径，
其余行仍指向宿主机而找不到文件，失败记录因此从未上传（if-no-files-found: ignore 不报错）。容器 job 只能给一个路径。

开发环境不装 YAML 解析库，按工作流文件固定的两格缩进逐行解析：jobs 下两格缩进为 job，四格的 container 键表示容器 job，
六格的 "- " 开始一个步骤。
"""

from pathlib import Path
import re
import subprocess

import pytest

WORKFLOWS = Path(__file__).resolve().parents[2] / ".github" / "workflows"


def multiline_container_paths(text):
    """返回 [(job, 步骤序号)]：容器 job 中 path 为块标量（多行）的 artifact 步骤。"""
    found = []
    job, container, steps = None, False, []

    def flush():
        if job and container:
            found.extend((job, index) for index, step in enumerate(steps)
                         if re.search(r"uses: \S*/(upload|download)-artifact(@|\s|$)", step)
                         and re.search(r"^\s+path:\s*[|>]", step, re.M))

    in_jobs = False
    for line in text.splitlines():
        if re.match(r"^jobs:\s*$", line):
            in_jobs = True
            continue
        if not in_jobs:
            continue
        if re.match(r"^\S", line):
            break
        name = re.match(r"^  ([A-Za-z0-9_-]+):\s*$", line)
        if name:
            flush()
            job, container, steps = name.group(1), False, []
            continue
        if re.match(r"^    container:", line):
            container = True
        if re.match(r"^      - ", line):
            steps.append("")
        if steps:
            steps[-1] += line + "\n"
    flush()
    return found


def test_container_jobs_give_artifact_steps_a_single_path():
    files = sorted(WORKFLOWS.glob("*.yml"))
    assert files
    for path in files:
        assert multiline_container_paths(path.read_text()) == [], path.name


def test_detects_multiline_path_only_in_container_jobs():
    text = """name: x
jobs:
  boxed:
    runs-on: ubuntu-24.04
    container:
      image: example
    steps:
      - uses: actions/checkout@v1
      - name: 保存
        uses: actions/upload-artifact@v1
        with:
          path: |
            a
            b
      - uses: ./.github/actions/upload-artifact
        with:
          path: |
            a
            b
      - uses: actions/upload-artifact@v1
        with:
          path: single
  host:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/upload-artifact@v1
        with:
          path: |
            a
            b
"""
    assert multiline_container_paths(text) == [("boxed", 1), ("boxed", 2)]


def test_collect_records_drops_names_upload_artifact_rejects(tmp_path):
    # upload-artifact 拒绝名字含 " : < > | * ? 与回车、换行的文件，只要有一个整份记录就上传失败，而差分用例会建
    # 名为 a:b 的数据库目录。收集脚本剔除并列出这些条目，保留其余记录；在 CI 的 Linux（GNU find）与
    # macOS（BSD find、bash 3.2）上都运行。
    temp = tmp_path / "temp"
    run = temp / "diff-3.0.3-run"
    for bad in ["a:b", 'q"', "l<g>", "p|i", "s*t", "q?m", "c\rr", "n\nl"]:
        (run / "dbs" / bad).mkdir(parents=True)
        (run / "dbs" / bad / "f.json").write_text("x")
    (run / "dbs" / "ok").mkdir()
    (run / "dbs" / "ok" / "f.json").write_text("x")
    (run / "dbs" / "bad-link").symlink_to(run / "dbs" / "a:b")
    (run / "summary.json").write_text("x")
    (run / "x:y.txt").write_text("x")
    (temp / "smoke-3.14").mkdir()
    (temp / "smoke-3.14" / "sdk-install.log").write_text("x")
    script = WORKFLOWS.parent / "ci" / "collect_records.sh"
    result = subprocess.run(["bash", str(script), "*-run", "smoke-*/*.log"], cwd=temp, env={"RUNNER_TEMP": str(temp), "PATH": "/usr/bin:/bin"},
                            capture_output=True, text=True)
    assert result.returncode == 0, result.stderr
    dest = temp / "failure-records"
    assert not any(p.is_symlink() for p in dest.rglob("*"))
    kept = sorted(str(p.relative_to(dest)) for p in dest.rglob("*") if p.is_file())
    assert kept == ["diff-3.0.3-run/dbs/ok/f.json", "diff-3.0.3-run/summary.json", "smoke-3.14/sdk-install.log"]
    assert result.stdout.count("skipped (name not uploadable)") == 9
    assert "skipped (name not uploadable) diff-3.0.3-run/dbs/a:b\n" in result.stdout


# 工作流产物的有限重试（0021 第 11 条）：官方动作遇到 ENOTFOUND 等网络错误码直接失败，只能经仓库内的组合动作使用。
ACTIONS = WORKFLOWS.parent / "actions"
DELAYS = (5, 15, 45)


def artifact_steps(text):
    """返回 [(此前 checkout 出的目录集合, uses 的值, with 的键集合)]，按工作流中每个产物步骤一项。"""
    found, roots = [], set()
    for step in re.split(r"^(?=  [A-Za-z0-9_-]+:\s*$|      - )", text, flags=re.M):
        if re.match(r"  [A-Za-z0-9_-]+:\s*$", step.splitlines()[0] if step else ""):
            roots = set()
        uses = re.search(r"^\s+(?:- )?uses: (\S+)", step, re.M)
        if not uses:
            continue
        body = re.search(r"^        with:\n((?:          .*\n)+)", step + "\n", re.M)
        values = dict(re.findall(r"^          ([a-z-]+): ?(.*)$", body[1], re.M)) if body else {}
        if uses[1].startswith("actions/checkout@") and "repository" not in values:
            roots.add(values.get("path", "."))
        if re.search(r"(upload|download)-artifact", uses[1]):
            found.append((frozenset(roots), uses[1], frozenset(values)))
    return found


def artifact_step_problems(text):
    problems = []
    for roots, uses, keys in artifact_steps(text):
        local = re.fullmatch(r"\./(?:(\w+)/)?\.github/actions/((?:upload|download)-artifact)", uses)
        if not local:
            problems.append(f"{uses} bypasses the retrying action")
            continue
        if (local[1] or ".") not in roots:
            problems.append(f"{uses} is used before its checkout")
        # 执行机对组合动作未声明的输入只告警并丢弃。
        inputs = action_inputs((ACTIONS / local[2] / "action.yml").read_text())
        if keys - set(inputs) or {name for name, required in inputs.items() if required} - keys:
            problems.append(f"{uses} inputs differ: {sorted(keys)}")
    return problems


def action_inputs(text):
    section = re.search(r"^inputs:\n(.*?)^runs:", text, re.M | re.S)[1]
    parts = re.split(r"^  ([a-z-]+):\n", section, flags=re.M)[1:]
    return {name: "required: true" in body for name, body in zip(parts[::2], parts[1::2])}


def retry_action_problems(text):
    """组合动作须为四次相同的官方动作调用，前三次失败不使步骤失败，且只在上一次失败后才等待并再试。"""
    steps = re.split(r"^    - ", text.split("  steps:\n", 1)[1], flags=re.M)[1:]
    if len(steps) != 2 * len(DELAYS) + 1:
        return ["step count"]
    problems, calls = [], set()
    attempts = len(DELAYS) + 1
    for number in range(1, attempts + 1):
        call = steps[2 * (number - 1)]
        lines = [line.strip() for line in call.splitlines()]
        guard = [f"if: steps.attempt-{number - 1}.outcome == 'failure'"] if number > 1 else []
        tolerant = ["continue-on-error: true"] if number < attempts else []
        head = [f"id: attempt-{number}", *guard, *tolerant]
        if lines[:len(head)] != head:
            problems.append(f"attempt {number} conditions")
        calls.add("\n".join(lines[len(head):]))
        if number < attempts:
            wait, delay = steps[2 * number - 1], DELAYS[number - 1]
            if not wait.startswith(f"if: steps.attempt-{number}.outcome == 'failure'\n") \
                    or f"attempt {number} failed; retrying in {delay}s" not in wait \
                    or not wait.rstrip().endswith(f"sleep {delay}") or "::warning title=transport-retry::" not in wait:
                problems.append(f"wait {number}")
    if len(calls) != 1:
        problems.append("attempts differ")
    call = calls.pop()
    if not re.match(r"uses: actions/(upload|download)-artifact@[0-9a-f]{40} # v", call):
        problems.append("official action is not pinned")
    passed = dict(re.findall(r"^([a-z-]+): \$\{\{ inputs\.([a-z-]+) \}\}$", call, re.M))
    # with 中恰为全部输入：多出的键（如 overwrite、run-id）会改变语义，也算问题。
    keys = re.findall(r"^([a-z-]+): ", call.split("with:\n", 1)[1], re.M)
    if passed != {name: name for name in action_inputs(text)} or sorted(keys) != sorted(passed):
        problems.append("inputs are not passed through one to one")
    return problems


def test_workflows_use_artifacts_only_through_the_retrying_actions():
    total = 0
    for path in sorted(WORKFLOWS.glob("*.yml")):
        text = path.read_text()
        assert artifact_step_problems(text) == [], path.name
        total += len(artifact_steps(text))
        assert len(artifact_steps(text)) == len(re.findall(r"uses: \S*-artifact\b", text)), path.name
    assert total


def test_artifact_step_problems_detected():
    text = (WORKFLOWS / "pypi-publish.yml").read_text()
    local = "uses: ./default/.github/actions/upload-artifact"
    assert local in text
    for old, new, message in [
        (local, "uses: actions/upload-artifact@v1", "bypasses"),
        (local, "uses: ./.github/actions/upload-artifact", "before its checkout"),
        ("retention-days: 30", "retention-day: 30", "inputs differ"),
        ("          retention-days: 30\n", "", "inputs differ"),
    ]:
        assert any(message in problem for problem in artifact_step_problems(text.replace(old, new))), message


@pytest.mark.parametrize("kind", ["upload", "download"])
def test_retry_action_shape(kind):
    text = (ACTIONS / f"{kind}-artifact" / "action.yml").read_text()
    assert f"uses: actions/{kind}-artifact@" in text
    assert retry_action_problems(text) == []
    last = text.rindex("    - id: attempt-4")
    for changed in [
        text.replace("      continue-on-error: true\n", "", 1),
        text[:last] + text[last:].replace("      uses:", "      continue-on-error: true\n      uses:", 1),
        text.replace("if: steps.attempt-2.outcome == 'failure'", "if: always()", 1),
        text.replace("sleep 45", "sleep 450"),
        text.replace("title=transport-retry", "title=other", 1),
        text[:last] + text[last:].replace("        path: ${{ inputs.path }}\n", ""),
        text.replace("        path: ${{ inputs.path }}\n", ""),
        text.replace("        path: ${{ inputs.path }}\n", "        path: ${{ inputs.path }}\n        overwrite: true\n"),
        re.sub(r"@[0-9a-f]{40}", "@v1", text),
        text[:last],
    ]:
        assert changed != text and retry_action_problems(changed)
