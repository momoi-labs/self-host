const fs = require('node:fs')
const { execFileSync } = require('node:child_process')
const { id, dir, home, data, bin, env } = require('./instance.cjs')
const { open, read, save } = require(process.env.STACK_LOGIN_HELPER)

const action = process.argv[2]
check(process.env.STACK_HOME === home, 'Wrong Stack home')
const origin = fs.readFileSync(dir + '/url', 'utf8').trim()
const api = fs.readFileSync(data + '/api', 'utf8')
const config = home + '/.config/self-host/config.json'

function check(ok, message) {
  if (!ok) throw new Error(message)
}

function apps() {
  check((fs.statSync(config).mode & 0o777) === 0o600, 'CLI config must be private')
  check(JSON.parse(fs.readFileSync(config)).api_base_url === api, 'Wrong CLI instance')
  const output = execFileSync('self-host', ['apps', 'list'], { env, stdio: ['ignore', 'pipe', 'ignore'] })
  process.stdout.write(output)
}

async function main() {
  const login = action === 'login'
  const caFile = data + '/certs/ca.pem'
  const browser = login ? { url: origin + '/console', caFile } : read()
  check(new URL(browser.url).origin === origin && browser.caFile === caFile, 'Wrong saved instance')
  const { context, page } = await open(browser)
  context.setDefaultTimeout(10000)
  const button = name => page.getByRole('button', { name, exact: true })
  try {
    check(await page.evaluate(() => isSecureContext && location.origin) === origin, 'Wrong console origin')
    if (login) {
      const initial = JSON.parse(fs.readFileSync(data + '/config.json')).api_key
      await page.locator('#key').fill(initial)
      await page.locator('#passkey-name').fill('Stack ' + id)
      await button('Create a passkey').click()
      const [res] = await Promise.all([
        page.waitForResponse(origin + '/account/login/finish'),
        button('Log in with a passkey').click()
      ])
      check(res.ok() && (await res.json()).retired_root_key, 'Passkey login failed')
      await button('Skip for now').click()
      const retired = await fetch(api + '/whoami', {
        headers: { Authorization: 'Bearer ' + initial }, redirect: 'error'
      })
      check(retired.status === 401, 'Platform key still accepted')
    }
    await page.waitForURL(origin + '/console/')
    await page.locator('a[href="/console/#apps"]').first().waitFor({ state: 'attached' })
    const account = await page.evaluate(async () => {
      const response = await fetch('/account')
      if (!response.ok) throw new Error('Operator session refused')
      return response.json()
    })
    const keys = await context.credentials.get()
    check(account.root_key_retired && account.passkeys.length === 1 &&
      keys.length === 1 && keys[0].rpId === account.rp_id && account.rp_id === new URL(origin).hostname,
      'Missing Operator session or passkey')
    if (login) {
      await save(page, { caFile })
      console.log('Operator signed in. Platform key retired.')
    } else if (action === 'cli') {
      await page.goto(origin + '/console/#settings/access/api-keys')
      await button('New key').click()
      await page.locator('#key-label').fill('CLI ' + id)
      await page.getByRole('radio', { name: /Person/ }).click()
      const [step, created] = await Promise.all([
        page.waitForResponse(origin + '/account/step-up'),
        page.waitForResponse(r => r.url() === origin + '/api-keys' && r.request().method() === 'POST'),
        button('Confirm with passkey').click()
      ])
      check(step.ok() && created.status() === 201, 'Passkey confirmation failed')
      const result = await created.json()
      check(result.kind === 'human' && result.authorized_by.passkey === account.passkeys[0].id,
        'Person key was not authorized by this passkey')
      fs.mkdirSync(home + '/.config/self-host', { recursive: true })
      fs.writeFileSync(config, JSON.stringify({ api_base_url: api, api_key: '' }), { mode: 0o600 })
      execFileSync(bin, ['account', 'use-key'], {
        env, input: result.key + '\n', stdio: ['pipe', 'ignore', 'ignore']
      })
      apps()
      fs.writeFileSync(dir + '/cli.env', 'PATH=' + env.PATH + ':/usr/bin\nSTACK_CLI_FIRST=["self-host","apps","list"]\n')
      await save(page, { url: origin + '/console/', caFile })
    } else {
      console.log('Saved Operator session authenticated')
      apps()
    }
  } finally {
    await context.close()
  }
}

main().catch(error => {
  const reason = error instanceof SyntaxError ? 'Invalid JSON' : error.message.split('\n')[0]
  console.error('Self-Host ' + action + ' failed:', reason)
  process.exit(1)
})
