"use strict";

// Regression tests for the image pattern in pocket.schema.json.
// Dependency-free: loads the schema JSON and exercises the raw regex.

const test = require("node:test");
const assert = require("node:assert/strict");
const path = require("node:path");

const schema = require(path.join(__dirname, "pocket.schema.json"));
const imagePattern = new RegExp(schema.$defs.imageRef.pattern);

test("runtime and service images use the same reference grammar", () => {
  for (const spec of [schema.properties.runtime, schema.$defs.serviceSpec]) {
    assert.equal(spec.properties.image.$ref, "#/$defs/imageRef");
  }
  for (const image of [
    "localhost/pockets-hello:0.1.0",
    "node",
    "registry.example:5000/org/my__app:Build_1",
    `docker.io/library/node:26@sha256:${"ab".repeat(32)}`,
    `alpine@sha256:${"1".repeat(64)}`,
  ]) {
    assert.match(image, imagePattern);
  }
});

test("image pattern rejects malformed repository names, tags and digests", () => {
  for (const image of [
    "https://docker.io/app",
    "registry:port/app",
    "org//app",
    "org/App",
    "app:",
    "app:bad:tag",
    `app:${"a".repeat(129)}`,
    "app@",
    "node:26@sha256:abc",
    `app@sha256:${"0".repeat(65)}`,
    `app@sha256:${"g".repeat(64)}`,
    `app@sha256:${"A".repeat(64)}`,
  ]) {
    assert.doesNotMatch(image, imagePattern);
  }
});

test("image pattern rejects whitespace anywhere, including first character", () => {
  for (const value of [" image", "image ", "local host/img", "\timage", " "]) {
    assert.doesNotMatch(
      value,
      imagePattern,
      `expected ${JSON.stringify(value)} to be rejected`,
    );
  }
});

test("image pattern rejects leading hyphen and empty string", () => {
  for (const value of ["-flag", "-"]) {
    assert.doesNotMatch(
      value,
      imagePattern,
      `expected ${JSON.stringify(value)} to be rejected`,
    );
  }
  assert.doesNotMatch("", imagePattern);
});
