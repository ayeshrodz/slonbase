# Build a REST and realtime API on PostgreSQL

Define a table, get a REST API for it, and have every change reach the browser as it happens, also
when the change is made in SQL by another program. No polling, message broker or API code.

You need a running slonbase (the [quickstart](quickstart.md) takes about five minutes) and Node
22.12 or later for the listener. The examples use `http://127.0.0.1:8090`.

## 1. Define the table

In the dashboard, choose **New collection**, name it `orders` and add three fields: `customer`
(text), `total` (number) and `status` (select, with the values `new`, `paid` and `shipped`), and
an autodate field `created`, set on create. Under **API rules**, make the list and view rules
public (empty) for this example.

The same from a script, with a superuser's token ([how to get one](quickstart.md#3-call-the-api)):

```sh
curl http://127.0.0.1:8090/api/collections \
  -H "authorization: $TOKEN" -H 'content-type: application/json' \
  -d '{
    "name": "orders", "type": "base", "listRule": "", "viewRule": "",
    "fields": [
      { "name": "customer", "type": "text", "required": true },
      { "name": "total", "type": "number" },
      { "name": "status", "type": "select", "values": ["new", "paid", "shipped"] },
      { "name": "created", "type": "autodate", "onCreate": true }
    ]
  }'
```

This made a real table, `slonbase.orders`, and its API.

## 2. Use the REST API

Create an order. The create rule is still closed, so this needs the superuser's token:

```sh
curl http://127.0.0.1:8090/api/collections/orders/records \
  -H "authorization: $TOKEN" -H 'content-type: application/json' \
  -d '{ "customer": "Ann", "total": 42.5, "status": "paid" }'
```

Read them back, filtered and sorted. This works without a token, because the list rule is public:

```sh
curl -G http://127.0.0.1:8090/api/collections/orders/records \
  --data-urlencode 'filter=status = "paid" && total > 20' \
  --data-urlencode 'sort=-created'
```

Filters become parameterized SQL that can use your indexes. The whole language is in
[filters and rules](api/filtering.md).

## 3. Listen for changes

In a new folder, run `npm init -y` and `npm install slonbase`, and save this as `watch.mjs`:

```js
import Slonbase from "slonbase";

const sb = new Slonbase("http://127.0.0.1:8090");

await sb.collection("orders").subscribe("*", (e) => {
  console.log(e.action, e.record.customer, e.record.status);
});
console.log("listening");
```

Start it with `node watch.mjs` and leave it running. The same code works in a browser.

## 4. Change the data in SQL

Open `psql` on slonbase's database (after the one-command install:
`sudo -u postgres psql slonbase`) and change the table directly:

```sql
INSERT INTO slonbase.orders (id, customer, total, status, created)
VALUES (substr(md5(random()::text), 1, 15), 'Ben', 18, 'new', now());

UPDATE slonbase.orders SET status = 'shipped' WHERE customer = 'Ann';
```

The listener prints both, though neither went through the API:

```text
listening
create Ben new
update Ann shipped
```

An insert in SQL has to give the `id`, and the dates you want set: the API fills those in, the
table doesn't. SQL also skips the checks the API makes, such as the values a select field allows,
and doesn't run hooks.

## How it works

A trigger on each collection's table records every write, whoever makes it. Each slonbase instance
reads those changes from PostgreSQL and sends the record to the subscribers whose
[rules](api/filtering.md) allow them to see it, over Server-Sent Events. That is why it also works
with several instances behind a load balancer.

![A change, however it is made, is written to PostgreSQL, which tells every slonbase instance, and each sends it to the subscribers whose rules allow it](assets/diagrams/realtime-light.svg)

## Before you publish it

- **Close the rules.** An empty rule means everyone. To show people only their own orders, make
  an auth collection `users` (a new installation has none), add a relation field `owner` to `orders`
  that points to it, and use the first rule below for list and view. Subscribers then get only their
  own orders too, and an order without an owner is shown to superusers only.
- **Open the other rules with care.** Create, update and delete are still for superusers only. If
  your users are to write, don't let them choose the owner:

  ```text
  // list, view and delete
  @request.auth.id != "" && owner = @request.auth.id

  // create
  @request.auth.id != "" && @request.body.owner = @request.auth.id

  // update: an order can't be given to someone else
  @request.auth.id != "" && owner = @request.auth.id && (@request.body.owner:isset = false || @request.body.owner = @request.auth.id)
  ```

- **Load again after a reconnect.** Events sent while a client was away aren't repeated
  ([keeping a list up to date](api/realtime.md#keeping-a-list-up-to-date)).
- **Behind a proxy,** turn off response buffering for the API, or events arrive late
  ([reverse proxies](deployment.md#reverse-proxy)).

Next: [a complete web app](web-app.md) with sign-up, files and live updates, the
[realtime reference](api/realtime.md), or [scaling](scaling.md) to several instances.
