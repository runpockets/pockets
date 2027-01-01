# Open a Pocket to people outside your network with Cloudflare

Give friends or family a normal web address for one of your Pockets. They need
only a browser and an email address. You don't need to change your router.

Pockets doesn't set this up or manage it. You connect your own Cloudflare
account, and Cloudflare carries the traffic between your visitors and your
computer.

| You want to                         | Use                                              | You need                                       |
| ----------------------------------- | ------------------------------------------------ | ---------------------------------------------- |
| Try a quick test link               | [A temporary link](#share-a-temporary-link)      | `cloudflared` 2026.9.2 or later                |
| Give a Pocket its own fixed address | [Your own domain](#use-a-permanent-address)      | A Cloudflare account with a domain added to it |
| Reach Pockets from your own devices | **Share on your tailnet** in Pockets (Tailscale) | Tailscale on each device                       |

## Before you start

- **Don't publish the Pockets dashboard.** It runs on port `18786` and controls
  every Pocket you have. Publish only the address of a single Pocket.
- **Keep the sign-in step.** Without it, anyone who finds the address can open
  the Pocket. Many Pockets have no login of their own.
- **Some apps have their own login too.** Visitors sign in to Cloudflare first,
  then to the app, so they may also need an account there. Change any default
  password before you share the app.
- **Everyone you let in uses the same Pocket.** Unless the app has its own
  accounts, visitors can see and change whatever you can.
- **Cloudflare can read the traffic.** It decrypts each request before passing
  it to your computer.
- **Check that your app suits it.** Cloudflare's Free and Pro plans
  [limit each upload to 100 MB](https://developers.cloudflare.com/support/troubleshooting/http-status-codes/4xx-client-error/error-413),
  so large photo and video uploads can fail. Cloudflare also
  [restricts serving video and large files](https://developers.cloudflare.com/fundamentals/reference/policies-compliances/delivering-videos-with-cloudflare/)
  this way, so don't use it for media servers.

## Find your Pocket's port

Start the Pocket, then choose **Copy address** in Pockets. You get something
like `http://notes.localhost:18788`. The number at the end is the port.

In the steps below, use `http://127.0.0.1:<port>`, for example
`http://127.0.0.1:18788`. An installed Pocket keeps its port when it restarts or
updates. Use the installed Pocket, not its live preview.

## Install cloudflared

Install `cloudflared` on the computer that runs Pockets. On macOS:

```sh
brew install cloudflared
```

On Linux, follow
[Cloudflare's download page](https://developers.cloudflare.com/tunnel/downloads/).
Then check the version:

```sh
cloudflared --version
```

## Share a temporary link

> [!IMPORTANT]
> Temporary links with email sign-in are unreliable at the moment. A
> [reported Cloudflare problem](https://github.com/cloudflare/cloudflared/issues/1752)
> can sign visitors out seconds after they enter their code, which can leave them
> with a blank page. To share a Pocket with other people, use
> [a permanent address](#use-a-permanent-address).

Replace the port and the email address with your own:

```sh
cloudflared tunnel --url http://127.0.0.1:18788 --allowed-mail sam@example.com
```

Send your visitor the address it prints. They enter their email address and
sign in with the code Cloudflare sends them. To invite more people, repeat
`--allowed-mail` for each one.

**Always include `--allowed-mail`.** Without it, the link is open to anyone.

Press `Ctrl+C` to stop sharing. You get a different address each time.
Cloudflare intends these links for testing and doesn't guarantee they stay up.
They also
[don't support server-sent events](https://developers.cloudflare.com/tunnel/get-started/quick-tunnels/),
so some live-updating apps won't work properly.

## Use a permanent address

This example puts a Pocket at `notes.example.com`. Your domain must already be
active in your Cloudflare account. Cloudflare sometimes renames its menus, so
the labels may differ slightly.

Follow the steps in order. Setting up sign-in first means the Pocket is never
open to everyone.

### 1. Turn on email codes

1. In the Cloudflare dashboard, open **Zero Trust > Integrations > Identity
   providers**.
2. If **One-time PIN** isn't listed, select **Add new identity provider**, then
   **One-time PIN**.

### 2. Choose who can sign in

1. Open **Zero Trust > Access controls > Applications**.
2. Select **Create new application**, then **Self-hosted and private**.
3. Select **Add public hostname** and enter `notes` with your domain. Leave the
   path empty so that sign-in covers the whole Pocket.
4. Add a policy with the action **Allow**. Set it to include only the email
   addresses of the people you want to let in. Don't include **Everyone**.
5. Choose **One-time PIN** as the sign-in method.
6. Set **Session Duration**, which can be up to one month. When it runs out,
   visitors need a new code, and some apps show a blank page until they are
   reopened. A longer session makes that rarer, but a lost or shared device stays
   signed in for longer.
7. Select **Create**.

**Optional: keep new addresses private by default.** Create a second application
the same way, with `*` as the subdomain and a policy that allows only your own
email address. It covers any address you add later until you give that address
its own application. The more specific application always takes priority, so
people you allow into one Pocket can't open the others.

### 3. Connect your computer

1. Open **Networking > Tunnels** and select **Create a tunnel**. Give it a name,
   such as `pockets`.
2. Choose your operating system, then run the install command Cloudflare shows
   you. It looks like this:

   ```sh
   sudo cloudflared service install <TUNNEL_TOKEN>
   ```

   Treat the token like a password. Anyone who has it can run your tunnel.

3. Wait until the tunnel shows **Healthy**.

`cloudflared` now runs in the background and starts with your computer. One
tunnel can serve all your Pockets.

### 4. Add the address

1. Select your tunnel, open **Routes**, then select **Add route > Published
   application**.
2. Enter the same subdomain and domain as in step 2, for example `notes` and
   `example.com`.
3. Set **Service URL** to your Pocket, for example `http://127.0.0.1:18788`.
4. Save the route.

Use one level of subdomain, such as `notes.example.com`. Cloudflare's free
certificate
[doesn't cover deeper names](https://developers.cloudflare.com/ssl/edge-certificates/universal-ssl/)
such as `notes.alice.example.com` on a standard setup.

### 5. Check that it's protected

Open the address in a private browser window. You should see Cloudflare's
sign-in page, **not your Pocket**. Then check that:

- an address on your list receives a code and can open the Pocket
- an address that isn't on your list doesn't receive a code

Stay signed in for a minute, then reload the page to check that it still works.

If the Pocket opens without asking you to sign in, delete the route straight
away. Then check that the address in step 2 exactly matches the one in step 4.

For extra protection, edit the route and turn on **Protect with Access** under
**Additional application settings > Access settings**. `cloudflared` then
refuses any request that hasn't been through sign-in.

### 6. Tell the app its new address

Some apps put their own address in invitations, password resets and other links.
If yours has a setting for this, often called `BASE_URL` or "public URL", set it
to the new address, for example `https://notes.example.com`. Otherwise those
links may point to `localhost` and won't work for anyone else. In Pockets, these
settings are usually under **Runtime variables**. Restart the Pocket after
changing them.

### Add another Pocket

Repeat steps 2, 4, 5 and 6 with a new subdomain and that Pocket's port. Each
Pocket can have its own list of people.

## Remove access

- **One person:** remove their email address from the policy. Then open
  **Zero Trust > Team & Resources > Users**, select them, and choose
  **Action > Revoke** to end their current session. Do both, because removing
  the address may not sign them out.
- **One Pocket:** delete its route from the tunnel first, then its Access
  application. Deleting the application first could leave the Pocket open.
- **Everything:** run `sudo cloudflared service uninstall` on your computer.

Stopping a Pocket also makes it unreachable, but its address works again as soon
as the Pocket starts.

## Fix common problems

| Problem                                             | What to try                                                                                                                                           |
| --------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------- |
| Cloudflare shows a `502` error                      | Check that the Pocket is running and that the port in **Service URL** is right.                                                                       |
| The tunnel shows **Down**                           | Check that the computer is awake, online and running `cloudflared`.                                                                                   |
| The page is blank or shows a `404` after signing in | See [Blank page or 404 after signing in](#blank-page-or-404-after-signing-in).                                                                        |
| The code never arrives                              | Check that the email address is in the policy, then look in spam. Codes expire after 10 minutes.                                                      |
| The browser reports an SSL error                    | Use one level of subdomain, such as `notes.example.com`.                                                                                              |
| Uploads fail with a `413` error                     | The file is over your Cloudflare plan's upload limit.                                                                                                 |
| The app rejects the address or its sign-in loops    | Add the public address to the app's own trusted host or public URL setting, if it has one. In Pockets, these are usually under **Runtime variables**. |
| Links from the app open `localhost`                 | See [Tell the app its new address](#6-tell-the-app-its-new-address).                                                                                  |
| A phone or TV app can't connect                     | Those apps usually can't get past the browser sign-in page. Use **Share on your tailnet** instead.                                                    |

### Blank page or 404 after signing in

This usually means the visitor's sign-in has ended. The browser then asks for
the app's scripts and styles, Cloudflare redirects those requests to its sign-in
page, and the browser blocks them. You might also see:

- repeated requests for an email code
- cross-origin (CORS) errors in the browser console, such as
  `CORS Missing Allow Origin`

**With a temporary link,** the likely cause is
[Cloudflare's short sign-in problem](https://github.com/cloudflare/cloudflared/issues/1752).
In our tests, sign-in ended after 7 to 8 seconds. Any app can be affected, even
if it seems to load at first, and changing the Pocket won't fix it. Use
[a permanent address](#use-a-permanent-address) instead, or **Share on your
tailnet** for your own devices.

**With a permanent address,** open the main address again, such as
`https://notes.example.com`, and sign in. If it happens often, choose a longer
**Session Duration** in the Access application.

**To check the cause:**

1. Open the Pocket's local address on the computer running Pockets. If it fails
   there too, the problem is in the Pocket.
2. Open the shared address and sign in. Then open your browser's developer tools,
   select **Network**, and reload the page.
3. Look for script (`.js`) or style (`.css`) requests with a `302` status that
   lead to a Cloudflare sign-in address. Those mean the sign-in has ended.

Don't remove `--allowed-mail` or the Access application to get around this. That
opens the Pocket to anyone with the address.

## Cloudflare's documentation

- [Create a tunnel](https://developers.cloudflare.com/tunnel/get-started/)
- [Protect an application with Access](https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/self-hosted-public-app/)
- [One-time PIN sign-in](https://developers.cloudflare.com/cloudflare-one/integrations/identity-providers/one-time-pin/)
- [Temporary links (Quick Tunnels)](https://developers.cloudflare.com/tunnel/get-started/quick-tunnels/)
- [End a visitor's session](https://developers.cloudflare.com/cloudflare-one/access-controls/access-settings/session-management/)
