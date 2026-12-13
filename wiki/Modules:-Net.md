# Net

## Upload & Download

Names: `net.upload`, `net.download`

Shows the current network transfer speed. `net.upload` shows the upload speed, `net.download` shows the download speed.<br>
Both modules are updated once per second by a shared listener which reads stats from `/proc/net/dev` for the interface used by the default route (found in `/proc/net/route`), see [kernel.org](https://docs.kernel.org/filesystems/proc.html#network-device-information).

You can override the default settings defined in [Module Styling](./Modules.md) by setting them in this section: `module:net.upload` or `module:net.download`.
| Option | Description | Data type | Default |
| ------ | ----------- | --------- | ------- |
| icon | the icon to use | String | 󰕒 for `net.upload`, 󰇚 for `net.download` |

The speed is displayed in `B/s`, `KB/s` or `MB/s` depending on its magnitude.


## Public IP

Name: `net.public_ip`

Shows your public IP address. The module fetches the public IP on start and then polls at regular intervals using https://ip.me/.<br>
The module has its own independent subscription that fetches the public IP address at the configured interval.

You can override the default settings defined in [Module Styling](./Modules.md) by setting them in this section: `module:net.public_ip`.
| Option                   | Description                                                                                | Data type | Default        |
|--------------------------|--------------------------------------------------------------------------------------------|-----------|----------------|
| icon                     | the icon to use                                                                            | String    | 📍︎             |
| interval                 | seconds between public IP fetches                                                          | Integer   | 300            |
| url                      | URL to fetch public IP from; the response body must be a bare IP address                   | String    | https://ip.me/ |
| read_hosts               | whether names are looked up from `/etc/hosts`                                              | Boolean   | true           |
| `[.known_ip]` subsection | one key per known public IP; the value is the name shown instead of the IP when it matches | String    | none           |

In addition to the `[.known_ip]` config keys, names are also looked up from `/etc/hosts` (set `read_hosts = false` to skip it): when the fetched IP has an entry there, its hostname is shown instead of the raw IP. When an IP maps to more than one name (several hostnames on one line, or the same IP on several lines), only the last one is used. Config entries take precedence over `/etc/hosts` entries for the same IP.

**Example:**
```ini
[module:net.public_ip]
[.known_ip]
203.0.113.25 = Home
198.51.100.7 = Office
```
