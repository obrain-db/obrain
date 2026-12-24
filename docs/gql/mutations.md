---
title: Mutations
description: Creating, updating and deleting graph data in GQL.
tags:
  - gql
  - mutations
---

# Mutations

GQL supports mutations for creating, updating and deleting graph data.

## Creating Nodes

```sql
-- Create a node
INSERT (:Person {name: 'Alix', age: 30})

-- Create multiple nodes
INSERT (:Person {name: 'Alix'})
INSERT (:Person {name: 'Gus'})

-- Create with multiple labels
INSERT (:Person:Employee {name: 'Harm'})
```

## Creating Edges

```sql
-- Create an edge between existing nodes
MATCH (a:Person {name: 'Alix'}), (b:Person {name: 'Gus'})
INSERT (a)-[:KNOWS]->(b)

-- Create edge with properties
MATCH (a:Person {name: 'Alix'}), (b:Person {name: 'Gus'})
INSERT (a)-[:KNOWS {since: 2020, strength: 'close'}]->(b)
```

## Updating Properties

```sql
-- Set a property
MATCH (p:Person {name: 'Alix'})
SET p.age = 31

-- Set multiple properties
MATCH (p:Person {name: 'Alix'})
SET p.age = 31, p.city = 'New York'

-- Set from another property
MATCH (p:Person)
SET p.displayName = p.firstName + ' ' + p.lastName
```

## Removing Properties

```sql
-- Remove a property
MATCH (p:Person {name: 'Alix'})
REMOVE p.temporaryField

-- Set to null (equivalent)
MATCH (p:Person {name: 'Alix'})
SET p.temporaryField = null
```

## Map Property Operations

### Replace All Properties

`SET n = {map}` replaces all existing properties with the map contents:

```sql
-- Replace all properties on a node
MATCH (p:Person {name: 'Alix'})
SET p = {name: 'Alix', age: 31, city: 'NYC'}
-- Any properties not in the map are removed
```

### Merge Properties

`SET n += {map}` merges the map into existing properties, keeping properties not in the map:

```sql
-- Add or update properties, keep existing ones
MATCH (p:Person {name: 'Alix'})
SET p += {city: 'NYC', role: 'engineer'}
-- Existing properties like name and age are preserved
```

## Label Operations

```sql
-- Add labels to a node
MATCH (p:Person {name: 'Alix'})
SET p:Employee:Manager

-- Remove a label
MATCH (p:Person {name: 'Alix'})
REMOVE p:Manager
```

## Deleting Nodes

GQL supports two delete modes for nodes:

```sql
-- DELETE (or NODETACH DELETE): errors if the node has edges
MATCH (p:Person {name: 'Alix'})
DELETE p

-- Explicit NODETACH (same behavior as bare DELETE)
MATCH (p:Person {name: 'Alix'})
NODETACH DELETE p

-- DETACH DELETE: delete the node and all its connected edges
MATCH (p:Person {name: 'Alix'})
DETACH DELETE p
```

!!! tip
    Use `DELETE` (without DETACH) when you want to ensure no edges are accidentally removed. The query will fail if the node still has connections, giving you a chance to handle them explicitly.

A `DELETE` must follow a `MATCH` (or a `NEXT`) that binds what it deletes. Written alone, `DELETE p` is rejected with an error, because `p` is bound to nothing; nothing is deleted. To empty a graph, write `MATCH (n) DETACH DELETE n`.

## Deleting Edges

```sql
-- Delete specific edge
MATCH (a:Person {name: 'Alix'})-[r:KNOWS]->(b:Person {name: 'Gus'})
DELETE r

-- Delete all edges of a type from a node
MATCH (p:Person {name: 'Alix'})-[r:KNOWS]->()
DELETE r
```

## DELETE with Expressions

DELETE targets can be general expressions, not just plain variables (GD04):

```sql
-- Delete using a property access expression
MATCH (n:Person)-[:MANAGES]->(dept:Department)
DELETE dept

-- Delete with a function expression
MATCH (n:Person)-[:HAS]->(item)
WHERE item.expired = true
DELETE item
```

## UNWIND (List Expansion)

Expand a list into individual rows. Useful for batch operations.

```sql
-- Unwind a literal list
UNWIND [1, 2, 3] AS x
RETURN x

-- Unwind with parameters (Python: db.execute(query, {'names': ['Alix', 'Gus']}))
UNWIND $names AS name
RETURN name

-- Batch create edges from a parameter list
UNWIND $edges AS e
MATCH (a:Person {name: e.from}), (b:Person {name: e.to})
INSERT (a)-[:KNOWS]->(b)
```

## FOR (GQL Standard List Iteration)

The GQL standard equivalent of UNWIND (ISO/IEC 39075 section 14.8).

```sql
-- Iterate over a list
FOR x IN [4, 5, 6]
RETURN x

-- Batch insert nodes
FOR person IN $people
INSERT (:Person {name: person.name, age: person.age})
```

### FOR WITH ORDINALITY / OFFSET

Track the position of each element during iteration:

```sql
-- 1-based index (ORDINALITY)
FOR x IN ['a', 'b', 'c'] WITH ORDINALITY i
RETURN x, i
-- Returns: ('a', 1), ('b', 2), ('c', 3)

-- 0-based index (OFFSET)
FOR x IN ['a', 'b', 'c'] WITH OFFSET i
RETURN x, i
-- Returns: ('a', 0), ('b', 1), ('c', 2)
```

## Merge (Upsert)

```sql
-- Create if not exists, match if exists
MERGE (p:Person {email: 'alix@example.com'})
SET p.lastSeen = timestamp()
RETURN p

-- Merge with different actions
MERGE (p:Person {email: 'alix@example.com'})
ON CREATE SET p.created = timestamp()
ON MATCH SET p.lastSeen = timestamp()
RETURN p
```

Both actions work like `SET`: an item can write any variable in scope, and read what the
previous ones wrote.

```sql
-- Count the visits on the person, and the new visitors on the page
MATCH (page:Page {url: '/'})
MERGE (p:Person {email: 'alix@example.com'})
ON CREATE SET p.visits = 1, page.visitors = page.visitors + 1
ON MATCH SET p.visits = p.visits + 1
```

A relationship is merged between two nodes. Without an arrow, a relationship in either
direction matches, and a new one goes from left to right.

```sql
MATCH (a:Person {name: 'Alix'}), (b:Person {name: 'Gus'})
MERGE (a)<-[r:KNOWS]-(b)
ON CREATE SET r.since = 2024
```

A path is merged one step at a time: each node described by a label or a property is found or
created on its own, then each relationship. `ON CREATE` and `ON MATCH` accept a single
relationship.

```sql
-- Same as MERGE (a)-[:WORKS_AT]->(c:Company {name: 'Acme'})
--         MERGE (c)-[:LOCATED_IN]->(:City {name: 'Lyon'})
MATCH (a:Person {name: 'Alix'})
MERGE (a)-[:WORKS_AT]->(c:Company {name: 'Acme'})-[:LOCATED_IN]->(:City {name: 'Lyon'})
```
