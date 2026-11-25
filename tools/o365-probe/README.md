# o365-probe

A tiny, standalone tool that answers one question before Gleaner invests in Outlook support:

> Does my organisation's Office 365 tenant allow **my own** Entra app to read my mailbox over
> IMAP with OAuth (XOAUTH2)?

It is deliberately *not* part of the Gleaner workspace (it has its own `Cargo.toml` and
`Cargo.lock`, and the root `Cargo.toml` excludes it).

What it does, in order:

1. Starts an OAuth **device code** flow against Entra ID with the scope
   `https://outlook.office.com/IMAP.AccessAsUser.All offline_access`. You open a URL and type a
   code in your browser, signing in as the mailbox you want to test.
2. Logs in to `outlook.office365.com:993` with **XOAUTH2**.
3. Runs `STATUS INBOX (MESSAGES)` (read-only) and prints the message count.

If anything fails it prints the `AADSTS<code>` and what it usually means. The access token only
lives in memory: it is never written to disk and never printed.

## 1. Register an app in Entra

You need rights to register applications in the tenant. (If you cannot, that is itself the
answer: ask your administrator whether users may register apps, or to register one for you.)

1. Open the [Entra admin center](https://entra.microsoft.com) > **Identity** > **Applications** >
   **App registrations** > **New registration**.
2. Name: anything (e.g. `gleaner-probe`). Supported account types: **Accounts in this
   organizational directory only**. Redirect URI: leave empty. Register.
3. **Authentication** > **Advanced settings** > **Allow public client flows** = **Yes**. Save.
   (Without this the device code flow fails with `AADSTS7000218`.)
4. **API permissions** > **Add a permission** > **APIs my organization uses** > search
   **Office 365 Exchange Online** > **Delegated permissions** > tick **IMAP.AccessAsUser.All** >
   Add. (`offline_access` is requested at sign-in and does not need to be added.)
5. If the **Grant admin consent** button is available to you, press it. Otherwise you consent
   yourself on first sign-in, or the tenant answers with an admin-consent error. Either outcome
   is useful information.
6. From the **Overview** page copy the **Application (client) ID** and the **Directory (tenant)
   ID**.

## 2. Run it

From the repository root:

```sh
cargo run --manifest-path tools/o365-probe/Cargo.toml -- \
  --client-id <APPLICATION_ID> --tenant <DIRECTORY_ID>
```

Options (also available as environment variables):

| Flag          | Environment            | Meaning                                                                 |
|---------------|------------------------|-------------------------------------------------------------------------|
| `--client-id` | `O365_PROBE_CLIENT_ID` | Application (client) ID. Required.                                      |
| `--tenant`    | `O365_PROBE_TENANT`    | Directory ID or domain. Required (single-tenant apps fail without it).  |
| `--user`      | -                      | Mailbox address for XOAUTH2. Default: the `upn` claim of the token.     |

Follow the printed instructions: open the URL, enter the code, sign in with the mailbox account.
The output is Turkish.

## 3. Reading the result

| Result                                 | Meaning                                                                    |
|----------------------------------------|----------------------------------------------------------------------------|
| `SONUÇ: izin var — INBOX'ta N mesaj`   | The tenant allows IMAP OAuth for your own app. Outlook support is viable.  |
| `SONUÇ: izin var — ... sayısı okunamadı` | Same answer (login succeeded); only the message count could not be read. |
| `SONUÇ: AADSTS50194`                   | App is single-tenant; pass `--tenant <Directory ID>`. Not a tenant refusal. |
| `SONUÇ: AADSTS65001` / `AADSTS90094`   | Consent is missing / admin consent is required. Ask your administrator.    |
| `SONUÇ: AADSTS53003` / `AADSTS530003`  | Conditional Access blocks the sign-in (policy, device, location).          |
| `SONUÇ: AADSTS7000218`                 | "Allow public client flows" is not enabled (step 3).                       |
| `SONUÇ: başarısız — IMAP girişi reddedildi` | A token was issued but Exchange refused IMAP: IMAP is disabled for the mailbox (`Get-CASMailbox`) or tenant, or the Exchange service principal is missing. |

The exit code is `0` when access works and `1` otherwise.

Please record the final `SONUÇ:` line (and the `AADSTS` code if any); it feeds the open
question about Outlook support in the Gleaner PRD. Do not paste tokens anywhere; the tool never
prints them.

## Build

```sh
cargo build --manifest-path tools/o365-probe/Cargo.toml
cargo test  --manifest-path tools/o365-probe/Cargo.toml
```
