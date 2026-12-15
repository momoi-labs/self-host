const fs = require('node:fs')
const path = require('node:path')

process.umask(0o077)
const { STACK_ID: id, STACK_DIR: dir } = process.env
if (!/^[a-z0-9][a-z0-9-]{0,49}$/.test(id || '') || !dir || !path.isAbsolute(dir) ||
    path.basename(dir) !== id || fs.realpathSync(dir) !== dir ||
    (fs.statSync(dir).mode & 0o777) !== 0o700) {
  throw new Error('Expected a private Stack instance directory')
}

const home = dir + '/home'
const data = dir + '/self-host'
const bin = path.resolve('target/debug/self-host')
const env = {
  HOME: home, PATH: path.dirname(bin), TMPDIR: dir, LANG: 'C.UTF-8',
  DOCKER_HOST: 'unix://' + dir + '/no-docker.sock'
}

module.exports = { id, dir, home, data, bin, env }
