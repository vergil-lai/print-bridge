import { createServer } from 'node:http';

const port = Number(process.env.PORT || 18080);
const token = 'dev-token';
const fileUrl =
  'https://raw.githubusercontent.com/vergil-lai/print-bridge-jssdk/main/examples/assets/printbridge-a4-sample.pdf';

// Use a transaction and a unique event_id index in production.
const seen = new Set();
const lastSeq = new Map();

const server = createServer(async (request, response) => {
  const separate = request.url === '/heartbeat';
  if (!separate && request.url !== '/print-task') {
    sendJson(response, 404, { error: 'not_found' });
    return;
  }

  if (!isAuthorized(request, separate ? 'monitor-token' : token)) {
    sendJson(response, 401, { error: 'unauthorized' });
    return;
  }

  if (separate && request.method !== 'POST') {
    sendJson(response, 405, { error: 'method_not_allowed' });
    return;
  }
  const test = request.headers['x-printbridge-test'] === 'true';
  if (test && request.method !== 'POST') {
    handleConnectionTest(request, response);
    return;
  }

  if (request.method === 'GET') {
    sendJson(response, 200, {
      type: 'print',
      request_id: 'REQ-NODE-PDF',
      job_id: 'JOB-NODE-PDF',
      format: 'pdf',
      file_url: fileUrl,
      copies: 1,
    });
    return;
  }

  if (request.method === 'POST') {
    const report = await readJson(request).catch(() => null);
    if (separate || report?.event === 'heartbeat') {
      if (report?.event !== 'heartbeat' || report.schema_version !== 1 ||
          report.device_id !== (process.env.DEVICE_ID || 'warehouse-01') ||
          report.device_id !== request.headers['x-printbridge-device-id'] ||
          !report.event_id || !report.session_id || !Number.isSafeInteger(report.seq) ||
          report.seq < (test ? 0 : 1)) {
        sendJson(response, 400, { error: 'invalid_heartbeat' });
        return;
      }
      // Route validated non-test events to storage as in the PHP example.
      if (!test) console.log('Heartbeat received', report.device_id);
      response.writeHead(204).end();
      return;
    }
    if (test) return handleConnectionTest(request, response);
    if (!report) return sendJson(response, 400, { error: 'invalid_json' });
    if (report.event === 'job_status') {
      const { event_id, attempt_id, seq, status, reasons } = report;
      if (!event_id || !attempt_id || !Number.isSafeInteger(seq) || seq < 1) {
        sendJson(response, 400, { error: 'invalid_tracking_event' });
        return;
      }
      if (!seen.has(event_id) && seq > (lastSeq.get(attempt_id) ?? 0)) {
        seen.add(event_id);
        lastSeq.set(attempt_id, seq);
        console.log('Job progress', { attempt_id, seq, status, reasons });
      }
    } else {
      console.log('PrintBridge status report', report.job_id, report.status);
    }
    response.writeHead(204);
    response.end();
    return;
  }

  sendJson(response, 405, { error: 'method_not_allowed' });
});

server.listen(port, '127.0.0.1', () => {
  console.log(`Remote task example listening on http://127.0.0.1:${port}/print-task`);
});

function handleConnectionTest(request, response) {
  if (request.method === 'GET') {
    response.writeHead(204);
    response.end();
    return;
  }

  if (request.method === 'POST') {
    response.writeHead(204);
    response.end();
    return;
  }

  sendJson(response, 405, { error: 'method_not_allowed' });
}

function isAuthorized(request, expected) {
  return request.headers.authorization === `Bearer ${expected}`;
}

function sendJson(response, statusCode, body) {
  response.writeHead(statusCode, { 'content-type': 'application/json; charset=utf-8' });
  response.end(JSON.stringify(body));
}

async function readJson(request) {
  const chunks = [];
  for await (const chunk of request) {
    chunks.push(chunk);
  }

  const body = Buffer.concat(chunks).toString('utf8');
  return body ? JSON.parse(body) : null;
}
