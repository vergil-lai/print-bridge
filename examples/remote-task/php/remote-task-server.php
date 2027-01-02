<?php

declare(strict_types=1);

// Each demo credential is scoped to one workstation.
$device = getenv('DEVICE_ID') ?: 'warehouse-01';
if (PHP_SAPI === 'cli') {
    $state = load_state(database(), $device);
    $now = time();
    $state['online'] = !isset($state['last_seen_at']) ? 'unknown'
        : ($now - $state['last_seen_at'] > $state['ttl'] ? 'timeout' : 'online');
    foreach ($state['printers'] as &$printer) {
        $ttl = $printer['ttl'] ?? 40;
        foreach (['queue','device'] as $source) {
            $sample = &$printer[$source];
            $sample['stale'] = ($sample['stale'] ?? true) || empty($sample['observed_at'])
                || $state['online'] !== 'online' || $now - $printer['seen'] > $ttl
                || $now - strtotime($sample['observed_at']) > $ttl;
        }
    }
    echo json_encode($state, JSON_PRETTY_PRINT | JSON_UNESCAPED_UNICODE), PHP_EOL;
    exit;
}
$path = parse_url($_SERVER['REQUEST_URI'] ?? '/', PHP_URL_PATH);
$separate = $path === '/heartbeat';
$token = $separate ? 'monitor-token' : 'dev-token';
$fileUrl = 'https://raw.githubusercontent.com/vergil-lai/print-bridge-jssdk/main/examples/assets/printbridge-a4-sample.jpg';
$format = 'image';

if (!$separate && $path !== '/print-task') {
    send_json(404, ['error' => 'not_found']);
}

if (($_SERVER['HTTP_AUTHORIZATION'] ?? '') !== 'Bearer ' . $token) {
    send_json(401, ['error' => 'unauthorized']);
}

$method = $_SERVER['REQUEST_METHOD'] ?? 'GET';

$test = ($_SERVER['HTTP_X_PRINTBRIDGE_TEST'] ?? '') === 'true';
if ($separate && $method !== 'POST') {
    send_json(405, ['error' => 'method_not_allowed']);
}
if ($test && $method === 'GET') {
    http_response_code(204);
    exit;
}

if ($method === 'GET') {
    $job = [
        'type' => 'print',
        'request_id' => 'REQ-PHP-IMAGE',
        'job_id' => 'JOB-PHP-IMAGE',
        'format' => $format,
        'file_url' => $fileUrl,
        'copies' => 1,
    ];
    $target = getenv('PRINT_PROFILE');
    if ($target !== false && $target !== '') {
        if (($_SERVER['HTTP_X_PRINTBRIDGE_DEVICE_ID'] ?? '') !== $device) {
            send_json(403, ['error' => 'wrong_device']);
        }
        foreach (load_state(database(), $device)['profiles'] ?? [] as $profile) {
            if ($profile['available'] && strcasecmp($profile['id'], $target) === 0) {
                $job['profile'] = $profile['id'];
                $job['job_id'] .= '-' . strtolower($target);
                send_json(200, $job);
            }
        }
        http_response_code(204);
        exit;
    }
    send_json(200, $job);
}

if ($method === 'POST') {
    $body = file_get_contents('php://input') ?: 'null';
    $report = json_decode($body, true);
    if ($separate || ($report['event'] ?? '') === 'heartbeat') {
        if (($report['event'] ?? '') !== 'heartbeat' || ($report['schema_version'] ?? null) !== 1
            || ($report['device_id'] ?? '') !== $device || ($_SERVER['HTTP_X_PRINTBRIDGE_DEVICE_ID'] ?? '') !== $device
            || !is_string($report['session_id'] ?? null) || !$report['session_id']
            || !is_string($report['event_id'] ?? null) || !$report['event_id']
            || !is_int($report['seq'] ?? null) || $report['seq'] < ($test ? 0 : 1)
            || !is_int($report['interval_seconds'] ?? null) || !is_bool($report['printers_included'] ?? null)
            || ($report['printers_included'] && (!is_bool($report['snapshot_complete'] ?? null)
                || !is_array($report['printers'] ?? null) || !array_is_list($report['printers'])))) {
            send_json(400, ['error' => 'invalid_heartbeat']);
        }
        if ($report['printers_included']) {
            foreach ($report['printers'] as $p) {
                if (!is_string($p['printer_id'] ?? null) || !$p['printer_id'] || !is_string($p['name'] ?? null)
                    || !is_array($p['queue'] ?? null) || !is_array($p['device'] ?? null)) {
                    send_json(400, ['error' => 'invalid_printer']);
                }
            }
        }
        if (array_key_exists('profiles', $report)) {
            if (!is_array(json_decode($body)->profiles)) {
                send_json(400, ['error' => 'invalid_profiles']);
            }
            $ids = [];
            foreach ($report['profiles'] as $profile) {
                if (!is_string($profile['id'] ?? null) || !preg_match('/^[A-Za-z0-9_-]{1,64}$/D', $profile['id'])
                    || isset($ids[strtolower($profile['id'])])
                    || !is_string($profile['name'] ?? null) || trim($profile['name']) === ''
                    || !is_bool($profile['available'] ?? null)
                    || ($profile['available'] ? array_key_exists('error_code', $profile)
                        : !is_string($profile['error_code'] ?? null) || trim($profile['error_code']) === '')
                    || array_diff(array_keys($profile), ['id', 'name', 'available', 'error_code'])) {
                    send_json(400, ['error' => 'invalid_profile']);
                }
                $ids[strtolower($profile['id'])] = true;
            }
        }
        if (!$test) {
            receive(database(), $device, $report, time());
        }
        http_response_code(204);
        exit;
    }
    if ($test) {
        http_response_code(204);
        exit;
    }
    $fields = ($report['event'] ?? '') === 'job_status'
        ? ['attempt_id', 'event_id', 'seq', 'status', 'reasons']
        : ['job_id', 'status'];
    error_log(json_encode(array_intersect_key((array) $report, array_flip($fields))));
    http_response_code(204);
    exit;
}

send_json(405, ['error' => 'method_not_allowed']);

function send_json(int $statusCode, array $body): never
{
    http_response_code($statusCode);
    header('Content-Type: application/json; charset=utf-8');
    echo json_encode($body, JSON_UNESCAPED_SLASHES);
    exit;
}

function database(): PDO
{
    $db = new PDO('sqlite:' . (getenv('HEARTBEAT_DB') ?: sys_get_temp_dir() . '/printbridge-demo.sqlite'));
    $db->exec('CREATE TABLE IF NOT EXISTS agents (id TEXT PRIMARY KEY, state TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS events (id TEXT, event TEXT, PRIMARY KEY(id,event));
        CREATE TABLE IF NOT EXISTS retired (id TEXT, session TEXT, PRIMARY KEY(id,session))');
    return $db;
}

function load_state(PDO $db, string $device): array
{
    $query = $db->prepare('SELECT state FROM agents WHERE id=?');
    $query->execute([$device]);
    return json_decode($query->fetchColumn() ?: '{}', true, flags: JSON_THROW_ON_ERROR) + ['printers' => []];
}

function receive(PDO $db, string $device, array $event, int $now): void
{
    $db->exec('BEGIN IMMEDIATE');
    $state = load_state($db, $device);
    $session = $event['session_id'];
    $previous = $state['session'] ?? null;
    $check = $db->prepare('SELECT 1 FROM retired WHERE id=? AND session=?');
    $check->execute([$device, $session]);
    $insert = $db->prepare('INSERT OR IGNORE INTO events VALUES (?,?)');
    $insert->execute([$device, $event['event_id']]);
    if (!$insert->rowCount() || $check->fetchColumn() || ($session === $previous && $event['seq'] <= $state['seq'])) {
        $db->exec('COMMIT');
        return;
    }
    if ($previous !== null && $previous !== $session) {
        $db->prepare('INSERT INTO retired VALUES (?,?)')->execute([$device, $previous]);
    }
    $state['last_seen_at'] = $now;
    $state['ttl'] = 3 * max(10, min(3600, $event['interval_seconds'])) + 10;
    $state['session'] = $session;
    $state['seq'] = $event['seq'];
    if (isset($event['profiles'])) {
        $state['profiles'] = $event['profiles'];
    }
    if ($event['printers_included']) {
        $seen = [];
        foreach ($event['printers'] as $p) {
            $id = $p['printer_id'];
            $seen[$id] = true;
            $row = array_intersect_key($p, array_flip(['name','is_default','is_virtual']));
            foreach (['queue','device'] as $source) {
                $row[$source] = array_intersect_key($p[$source], array_flip([
                    'source','observed_at','stale','state','reasons','reachability','accepting_jobs','queued_jobs',
                ]));
            }
            $state['printers'][$id] = $row + ['seen' => $now, 'ttl' => $state['ttl'], 'missing' => 0, 'listed' => true];
        }
        if ($event['snapshot_complete']) {
            foreach ($state['printers'] as $id => &$row) {
                if (!isset($seen[$id]) && ++$row['missing'] >= 2) {
                    $row['listed'] = false;
                }
            }
        }
    }
    $db->prepare('INSERT OR REPLACE INTO agents VALUES (?,?)')
        ->execute([$device, json_encode($state, JSON_THROW_ON_ERROR)]);
    $db->exec('COMMIT');
}
