import assert from 'node:assert/strict';
import { test } from 'node:test';
import { captionUpdate, firstFittingWord } from '../src/lib/captions.ts';

const words = (text) => text.split(' ');

test('caption revision retains the unchanged prefix', () => {
  assert.deepEqual(
    captionUpdate(words('I like cats'), words('I like cats'), words('I like dogs')),
    {
      words: words('I like dogs'),
      keep: 2,
    },
  );
});

test('shorter hypothesis keeps the surviving words', () => {
  assert.deepEqual(captionUpdate(words('I like cats'), words('I like cats'), words('I like')), {
    words: words('I like'),
    keep: 2,
  });
});

test('revision preserves a visible suffix after overflow', () => {
  assert.deepEqual(
    captionUpdate(words('one two three four'), words('three four'), words('one two three five')),
    { words: words('three five'), keep: 1 },
  );
});

test('sliding window replaces the old phrase coherently', () => {
  assert.deepEqual(
    captionUpdate(words('one two three four'), words('three four'), words('a new sentence')),
    { words: words('a new sentence'), keep: 0 },
  );
});

test('sliding window keeps the words that are still spoken', () => {
  const previous = words('so today I want to talk about the new release');
  assert.deepEqual(
    captionUpdate(previous, previous, words('I want to talk about the new release and its bugs')),
    { words: words('I want to talk about the new release and its bugs'), keep: 8 },
  );
});

test('sliding window does not bring dropped words back', () => {
  assert.deepEqual(
    captionUpdate(
      words('so today I want to talk about the new release'),
      words('about the new release'),
      words('today I want to talk about the new release and its bugs'),
    ),
    { words: words('about the new release and its bugs'), keep: 4 },
  );
});

test('changed punctuation and case do not restart the caption', () => {
  assert.deepEqual(
    captionUpdate(
      words('well we should ship it'),
      words('we should ship it'),
      words('We should ship it, tomorrow'),
    ),
    { words: words('We should ship it, tomorrow'), keep: 4 },
  );
});

test('one shared word is not treated as the same phrase', () => {
  assert.deepEqual(
    captionUpdate(words('one two the four'), words('the four'), words('open the door')),
    { words: words('open the door'), keep: 0 },
  );
});

test('overflow drops the oldest words first', () => {
  assert.equal(firstFittingWord([50, 40, 30, 20], 200), 0);
  assert.equal(firstFittingWord([50, 40, 30, 20], 95), 1);
  assert.equal(firstFittingWord([50, 40, 30, 20], 50), 2);
  assert.equal(firstFittingWord([50, 400], 100), 1);
});
