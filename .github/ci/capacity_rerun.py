"""每晚的定时运行中，只因未分配到执行机而失败时自动重跑失败的 job，只重跑一次（0044 第 2 条）。

未分配到执行机的 job 没有任何步骤，且带 GitHub 的注解 `The job was not acquired by Runner`；只看步骤数不够：
排队中被手动取消的 job 同样没有步骤。汇总 job（`ci-pass`、`compare-pass`）随上游失败而失败，不参与判断；
它们自己也可能未分配到执行机，这时整个运行的结论为 cancelled 而不是 failure，工作流两种结论都接受。
只要有一个失败的 job 执行过步骤或没有该注解，就是真实失败、超时或人工取消，不重跑，留给失败记录处理（0044 第 3 条）。
环境变量：REPO（owner/repo）、RUN_ID、RUN_ATTEMPT；gh 使用 GH_TOKEN。
"""

import json
import os
import subprocess
import sys

SUMMARY_JOBS = {"ci-pass", "compare-pass"}
PASSED = {"success", "skipped"}
NOT_ACQUIRED = "was not acquired by Runner"


def capacity_only(jobs, annotations):
    """返回 (是否只因容量失败, 失败的 job 名)。annotations(job) 返回该 job 的注解消息列表。"""
    failed = [job for job in jobs if job["conclusion"] not in PASSED and job["name"] not in SUMMARY_JOBS]
    only = bool(failed) and all(
        not job.get("steps") and any(NOT_ACQUIRED in message for message in annotations(job)) for job in failed)
    return only, [job["name"] for job in failed]


def gh(*args):
    return subprocess.run(["gh", "api", *args], check=True, capture_output=True, text=True).stdout


def main():
    repo, run, attempt = os.environ["REPO"], os.environ["RUN_ID"], os.environ["RUN_ATTEMPT"]
    out = gh("--paginate", f"repos/{repo}/actions/runs/{run}/attempts/{attempt}/jobs?per_page=100", "--jq", ".jobs[]")
    jobs = [json.loads(line) for line in out.splitlines() if line.strip()]

    def annotations(job):
        text = gh("--paginate", f"repos/{repo}/check-runs/{job['id']}/annotations?per_page=100", "--jq", ".[].message")
        return text.splitlines()

    only, names = capacity_only(jobs, annotations)
    if not only:
        print(f"run {run}.{attempt}: not rerun; failed jobs {names} include one that ran steps or was not a capacity cancel")
        return 0
    gh("-X", "POST", f"repos/{repo}/actions/runs/{run}/rerun-failed-jobs")
    print(f"run {run}.{attempt}: rerun failed jobs {names}, none of which got a runner")
    return 0


if __name__ == "__main__":
    sys.exit(main())
