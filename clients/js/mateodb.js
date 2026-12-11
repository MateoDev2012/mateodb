// Minimal MateoDB client for JavaScript/TypeScript runtimes with fetch.
//
// Example:
//   const client = new Client("127.0.0.1:7700", "secret");
//   await client.put("users", "1", { name: "Mateo" });
//   console.log(await client.get("users", "1"));

export class MateoDBError extends Error {}

export class Client {
  constructor(addr = "127.0.0.1:7700", token = null) {
    this.base = `http://${addr}`;
    this.token = token;
  }

  async request(method, path, body) {
    const headers = {};
    if (body !== undefined) headers["Content-Type"] = "application/json";
    if (this.token) headers.Authorization = `Bearer ${this.token}`;
    const response = await fetch(this.base + path, {
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const data = await response.json();
    if (!response.ok) {
      throw new MateoDBError(`${response.status}: ${data.error ?? "request failed"}`);
    }
    return data;
  }

  health() { return this.request("GET", "/health"); }
  put(collection, key, value) { return this.request("PUT", `/v1/${encodeURIComponent(collection)}/${encodeURIComponent(key)}`, value); }
  get(collection, key) { return this.request("GET", `/v1/${encodeURIComponent(collection)}/${encodeURIComponent(key)}`); }
  delete(collection, key) { return this.request("DELETE", `/v1/${encodeURIComponent(collection)}/${encodeURIComponent(key)}`); }
  keys(collection) { return this.request("GET", `/v1/${encodeURIComponent(collection)}`); }
  sql(query) { return this.request("POST", "/v1/sql", { query }); }
}
