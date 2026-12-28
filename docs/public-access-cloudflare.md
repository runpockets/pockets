# Open a Pocket to people outside your network with Cloudflare

Give friends or family a normal web address for one of your Pockets. They need
only a browser and an email address. You don't need to change your router.

Pockets doesn't set this up or manage it. You connect your own Cloudflare
account, and Cloudflare carries the traffic between your visitors and your
computer.

| You want to                         | Use                                              | You need                                       |
| ----------------------------------- | ------------------------------------------------ | ---------------------------------------------- |
| Show someone a Pocket for a while   | [A temporary link](#share-a-temporary-link)      | `cloudflared` 2026.9.2 or later                |
| Give a Pocket its own fixed address | [Your own domain](#use-a-permanent-address)      | A Cloudflare account with a domain added to it |
| Reach Pockets from your own devices | **Share on your tailnet** in Pockets (Tailscale) | Tailscale on each device                       |

## Before you start

- **Don't publish the Pockets dashboard.** It runs on port `18786` and controls
  every Pocket you have. Publish only the address of a single Pocket.
- **Keep the sign-in step.** Without it, anyone who finds the address can open
  the Pocket. Many Pockets have no login of their own.
- **Everyone you let in uses the same Pocket.** Unless the app has its own
  accounts, visitors can see and change whatever you can.
- **Cloudflare can read the traffic.** It decrypts each request before passing
  it to your computer.
- **Check that your app suits it.** Cloudflare's Free and Pro plans
  [limit each upload to 100 MB](https://developers.cloudflare.com/support/troubleshooting/http-status-codes/4xx-client-error/error-413),
  so large photo and video uploads can fail. Cloudflare also
  [restricts serving video and large files](https://developers.cloudflare.com/fundamentals/reference/policies-compliances/delivering-videos-with-cloudflare/)
  this way, so don't use it for media servers such as Jellyfin.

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
5. Choose **One-time PIN** as the sign-in method, set how long a sign-in lasts,
   and select **Create**.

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

If the Pocket opens without asking you to sign in, delete the route straight
away. Then check that the address in step 2 exactly matches the one in step 4.

For extra protection, edit the route and turn on **Protect with Access** under
**Additional application settings > Access settings**. `cloudflared` then
refuses any request that hasn't been through sign-in.

### Add another Pocket

Repeat steps 2, 4 and 5 with a new subdomain and that Pocket's port. Each
Pocket can have its own list of people.

## Remove access

- **One person:** remove their email address from the policy. Then open
  **Zero Trust > Team & Resources > Users**, select them, and choose
  **Action > Revoke** to end their current session. Do both, because removing
  the address may not sign them out.
- **One Pocket:** delete its route from the tunnel first, then its Access
  application. Deleting the application first would leave the Pocket open.
- **Everything:** run `sudo cloudflared service uninstall` on your computer.

Stopping a Pocket also makes it unreachable, but its address works again as soon
as the Pocket starts.

## Fix common problems

| Problem                                          | What to try                                                                                                                                           |
| ------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------- |
| Cloudflare shows a `502` error                   | Check that the Pocket is running and that the port in **Service URL** is right.                                                                       |
| The tunnel shows **Down**                        | Check that the computer is awake, online and running `cloudflared`.                                                                                   |
| The code never arrives                           | Check that the email address is in the policy, then look in spam. Codes expire after 10 minutes.                                                      |
| The browser reports an SSL error                 | Use one level of subdomain, such as `notes.example.com`.                                                                                              |
| Uploads fail with a `413` error                  | The file is over your Cloudflare plan's upload limit.                                                                                                 |
| The app rejects the address or its sign-in loops | Add the public address to the app's own trusted host or public URL setting, if it has one. In Pockets, these are usually under **Runtime variables**. |
| A phone or TV app can't connect                  | Those apps usually can't get past the browser sign-in page. Use **Share on your tailnet** instead.                                                    |

## Cloudflare's documentation

- [Create a tunnel](https://developers.cloudflare.com/tunnel/get-started/)
- [Protect an application with Access](https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/self-hosted-public-app/)
- [One-time PIN sign-in](https://developers.cloudflare.com/cloudflare-one/integrations/identity-providers/one-time-pin/)
- [Temporary links (Quick Tunnels)](https://developers.cloudflare.com/tunnel/get-started/quick-tunnels/)
- [End a visitor's session](https://developers.cloudflare.com/cloudflare-one/access-controls/access-settings/session-management/)
