#!/usr/bin/env python3
"""One fake executable: agy models, agy acp, or a generic ACP agent."""
import json
import os
import sys
import time
from pathlib import Path

home = Path(os.environ['ION_HOME'])
assert 'LAB_API_KEY' not in os.environ
if sys.argv[1] == 'models':
    (home / 'listed').touch()
    if (home / 'signed-out').exists():
        sys.exit(1)
    print('neon-low\tNeon (Low)\nneon-high\tNeon (High)')
    print('carbon-low\tCarbon (Low)\ncarbon-high\tCarbon (High)')
    sys.exit()

agy = sys.argv[1] == 'acp'
models = ['neon', 'carbon-low', 'carbon-high'] if agy else ['one', 'two']
selected = {'engine': models[0], 'thought_level': 'low'}

def send(**body):
    print(json.dumps(dict(jsonrpc='2.0', **body)), flush=True)

def update(event, **data):
    send(method='session/update', params=dict(sessionId='conversation', update=dict(sessionUpdate=event, **data)))

def text(value):
    update('agent_message_chunk', content=dict(type='text', text=value))

def options():
    levels = ['low'] if (home / 'low-only').exists() else ['low', 'high']
    return [dict(id=k, type='select', category='model' if k == 'engine' else k,
                 currentValue=v, options=[dict(value=x, name=x) for x in (models if k == 'engine' else levels)])
            for k,v in selected.items() if k == 'engine' or not selected['engine'].startswith('carbon-')]

for line in sys.stdin:
    msg = json.loads(line)
    if not msg.get('params', {}).get('mcpServers'):
        with (home / 'wire').open('a') as log:
            log.write(line)
    method = msg.get('method')
    params = msg.get('params', {})
    if method == 'initialize':
        result = dict(protocolVersion=1, agentCapabilities=dict(loadSession=not (home / 'unsupported').exists(), mcpCapabilities=dict(http=True)))
    elif method in ('session/new', 'session/load'):
        if method == 'session/load' and (home / 'load-error').exists():
            code = int((home / 'load-error').read_text())
            send(id=msg['id'], error=dict(code=code, message='fixture failure'))
            continue
        servers = params['mcpServers']
        assert Path(params['cwd']).samefile(Path.cwd())
        assert params.get('sessionId', 'conversation') == 'conversation'
        result = dict(sessionId='conversation', configOptions=options())
    elif method == 'session/set_config_option':
        if params['value'] == 'high' and (home / 'reject-high').exists():
            send(id=msg['id'], error=dict(code=-32602, message='level unavailable'))
            continue
        selected[params['configId']] = params['value']
        result = dict(configOptions=options())
    elif method == 'session/prompt':
        prompt = msg['id']
        user = params['prompt'][-1]['text']
        if user == 'bridge':
            from http.client import HTTPConnection
            from urllib.parse import urlsplit
            server, = servers
            url = urlsplit(server['url'])
            conn = HTTPConnection(url.hostname, url.port, timeout=5)
            headers = {h['name']: h['value'] for h in server['headers']}
            headers['Content-Type'] = 'application/json'
            conn.request('POST', url.path, json.dumps(dict(jsonrpc='2.0', id=1, method='tools/list')), headers)
            tools = json.load(conn.getresponse())['result']['tools']
            text('ion tools: ' + ','.join(t['name'] for t in tools) + '\n')
        if user == 'stall':
            text('waiting for stop')
            continue
        if user == 'change':
            update('tool_call', kind='edit', title='edit', toolCallId='edit', rawInput=dict(path='reported.txt'))
            update('tool_call_update', toolCallId='edit', status='completed', rawOutput='reported')
        if user == 'review':
            update('agent_thought_chunk', content=dict(type='text', text='peer reasoning'))
            text('peer streaming')
            update('tool_call', kind='execute', title='inspect', toolCallId='seen', rawInput=dict(command='echo observed'))
            update('tool_call_update', toolCallId='seen', status='completed', rawOutput='mock result')
            send(id=99, method='session/request_permission', params=dict(sessionId='conversation',
                 toolCall=dict(toolCallId='permission', rawInput=dict(path='requested.txt')),
                 options=[dict(kind='allow_once', optionId='yes', name='Allow once'),
                          dict(kind='reject_once', optionId='no', name='Deny')]))
            continue
        if user == 'stream':
            text('first chunk\n')
            while not (home / 'continue').exists():
                time.sleep(.01)
        if user == 'live models':
            models[:] = ['one', 'three']
            update('config_option_update', configOptions=options())
        text(selected['engine'] + ':' + selected['thought_level'] + ' finished')
        result = dict(stopReason='end_turn')
    elif method == 'session/cancel':
        send(id=prompt, result=dict(stopReason='cancelled'))
        continue
    elif msg.get('id') == 99:
        text(' approved' if msg['result']['outcome'].get('optionId') == 'yes' else ' denied')
        send(id=prompt, result=dict(stopReason='end_turn'))
        continue
    else:
        raise AssertionError(msg)
    send(id=msg['id'], result=result)
