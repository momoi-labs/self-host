const fs = require('node:fs')
const net = require('node:net')
const { randomBytes } = require('node:crypto')
const { once } = require('node:events')
const { execFileSync, spawn } = require('node:child_process')
const { setTimeout: delay } = require('node:timers/promises')
const { id, dir, data, bin, env } = require('./instance.cjs')

function down() {
  for (const file of [dir + '/url', dir + '/url.tmp', data]) {
    fs.rmSync(file, { recursive: true, force: true })
  }
}

async function ports() {
  const sockets = [0, 1, 2].map(() => net.createServer().listen(0, '127.0.0.1'))
  try {
    await Promise.all(sockets.map(socket => once(socket, 'listening')))
    return sockets.map(socket => socket.address().port)
  } finally {
    sockets.forEach(socket => socket.close())
  }
}

async function serve() {
  const suffix = id + '-' + randomBytes(4).toString('hex') + '.test'
  fs.mkdirSync(data)
  execFileSync(bin, ['init', '-D', data, '--dns', suffix, '--host-ip', '127.0.0.1'],
    { env, stdio: 'ignore' })
  const [api, http, https] = await ports()
  const host = 'console.' + suffix
  const origin = 'https://' + host + ':' + https
  const child = spawn('/usr/bin/setpriv', ['--pdeathsig', 'TERM', bin, 'serve', '-D', data, '--no-dns'], {
    stdio: 'ignore',
    env: {
      ...env, SELF_HOST_LISTEN: '127.0.0.1:' + api, SELF_HOST_PROXY_BIND_IP: '127.0.0.1',
      SELF_HOST_PROXY_HTTP_PORT: http, SELF_HOST_PROXY_HTTPS_PORT: https, SELF_HOST_CONSOLE_ORIGIN: origin
    }
  })
  const stopped = once(child, 'exit')
  const stop = () => child.kill('SIGTERM')
  process.on('SIGTERM', stop)
  process.on('SIGINT', stop)
  try {
    for (let i = 0; i < 150; i++) {
      if (child.exitCode !== null || child.signalCode) throw new Error('Self-Host stopped during startup')
      try {
        execFileSync('curl', ['-q', '-fsS', '--noproxy', '*', '--max-time', '1',
          '--cacert', data + '/certs/ca.pem', '--resolve', host + ':' + https + ':127.0.0.1',
          origin + '/console'], { stdio: 'ignore' })
      } catch {
        await delay(100)
        continue
      }
      fs.writeFileSync(data + '/api', 'http://127.0.0.1:' + api)
      fs.writeFileSync(dir + '/url.tmp', origin + '\n')
      fs.renameSync(dir + '/url.tmp', dir + '/url')
      const [code, signal] = await stopped
      if (code !== 0 && signal !== 'SIGTERM') throw new Error('Self-Host stopped unexpectedly')
      return
    }
    throw new Error('Timed out waiting for the Self-Host console')
  } finally {
    stop()
    await stopped
    down()
  }
}

if (process.argv[2] === 'down') down()
else serve().catch(error => {
  console.error(error.message)
  process.exit(1)
})
