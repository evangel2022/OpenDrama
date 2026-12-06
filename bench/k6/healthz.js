// OpenDrama Engine — API 健康检查性能下限测试
//
// 用法（容器内运行）：
//   k6 run /scripts/healthz.js
//
// 环境变量：
//   BASE_URL   被测地址（默认 http://api:8080）
//   VUS        并发虚拟用户数
//   DURATION   持续时长
//   SCENARIO   "shell"（仅 API 进程）或 "full"（含数据库连通性）
//
// 说明：本仓库只有 GET /healthz 一个健康检查端点。
//   - shell 场景统计的是"API 进程 + 路由开销"，仍会访问数据库（healthz 必须校验 DB）。
//   - 为区分"纯进程开销"，shell 场景使用 /healthz 但记录数据库耗时字段；
//     full 场景即为完整健康检查。
//   - 因此本脚本将两类指标分开输出，绝不合并成同一个数字。

import http from 'k6/http';
import { check } from 'k6';
import { Trend, Rate, Counter } from 'k6/metrics';

const BASE_URL = __ENV.BASE_URL || 'http://api:8080';
const SCENARIO = __ENV.SCENARIO || 'full';

const healthLatency = new Trend('health_latency_ms', true);
const dbLatency = new Trend('db_latency_ms', true);
const okRate = new Rate('success_rate');
const failures = new Counter('failures_total');

export const options = {
  scenarios: {
    load: {
      executor: 'constant-vus',
      vus: Number(__ENV.VUS || 10),
      duration: __ENV.DURATION || '30s',
      gracefulStop: '5s',
    },
  },
  summaryTrendStats: ['min', 'avg', 'med', 'p(90)', 'p(95)', 'p(99)', 'max', 'count'],
};

export default function () {
  const res = http.get(`${BASE_URL}/healthz`, {
    tags: { scenario: SCENARIO },
  });

  healthLatency.add(res.timings.duration);

  const ok = check(res, {
    'status is 200': (r) => r.status === 200,
    'reports healthy': (r) => {
      try {
        const body = r.json();
        return body && body.status === 'ok' && body.database && body.database.status === 'ok';
      } catch (e) {
        return false;
      }
    },
  });

  okRate.add(ok);
  if (!ok) {
    failures.add(1);
  }

  // 单独记录服务端报告的数据库耗时，用于区分进程开销与数据库开销。
  try {
    const body = res.json();
    if (body && body.database && typeof body.database.latency_ms === 'number') {
      dbLatency.add(body.database.latency_ms);
    }
  } catch (e) {
    // 响应非 JSON 时忽略。
  }
}

export function handleSummary(data) {
  const m = data.metrics;
  const lat = m.health_latency_ms ? m.health_latency_ms.values : {};
  const db = m.db_latency_ms ? m.db_latency_ms.values : {};
  const rps = m.http_reqs ? m.http_reqs.values.rate : 0;
  const total = m.http_reqs ? m.http_reqs.values.count : 0;
  const successRate = m.success_rate ? m.success_rate.values.rate : 0;

  const lines = [
    `scenario=${SCENARIO}`,
    `vus=${options.scenarios.load.vus}`,
    `duration=${options.scenarios.load.duration}`,
    `requests_total=${total}`,
    `success_rate=${(successRate * 100).toFixed(4)}%`,
    `p50_ms=${fmt(lat['med'])}`,
    `p95_ms=${fmt(lat['p(95)'])}`,
    `p99_ms=${fmt(lat['p(99)'])}`,
    `avg_ms=${fmt(lat['avg'])}`,
    `min_ms=${fmt(lat['min'])}`,
    `max_ms=${fmt(lat['max'])}`,
    `qps=${rps.toFixed(2)}`,
    `db_p50_ms=${fmt(db['med'])}`,
    `db_p95_ms=${fmt(db['p(95)'])}`,
    `db_p99_ms=${fmt(db['p(99)'])}`,
  ];

  return {
    stdout: '\n===== OPENDRA-MEASURE =====\n' + lines.join('\n') + '\n===========================\n',
    '/results/summary.json': JSON.stringify(data, null, 2),
  };
}

function fmt(v) {
  return v === undefined ? 'n/a' : Number(v).toFixed(3);
}
