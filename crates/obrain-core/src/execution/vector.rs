//! ValueVector for columnar data storage.

use arcstr::ArcStr;

use obrain_common::types::{EdgeId, LogicalType, NodeId, Value};

/// Default vector capacity (tuples per vector).
pub const DEFAULT_VECTOR_CAPACITY: usize = 2048;

/// A columnar vector of values.
///
/// ValueVector stores data in columnar format for efficient SIMD processing
/// and cache utilization during query execution.
#[derive(Debug, Clone)]
pub struct ValueVector {
    /// The logical type of values in this vector.
    data_type: LogicalType,
    /// The actual data storage.
    data: VectorData,
    /// Number of valid entries.
    len: usize,
    /// Validity bitmap (true = valid, false = null).
    validity: Option<Vec<bool>>,
}

/// La nature d'un identifiant rangé dans une colonne : nœud ou arête.
///
/// Un identifiant n'est qu'un entier, et nœuds et arêtes numérotent chacun
/// depuis zéro : le même entier désigne donc souvent les deux. Seule la colonne
/// sait lequel elle porte. Recopier une colonne en passant par [`Value`] perdait
/// cette information, et la lecture de propriété suivante allait à la mauvaise
/// entité (obrain#507).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NatureId {
    /// La colonne porte des identifiants de nœud.
    Noeud,
    /// La colonne porte des identifiants d'arête.
    Arete,
}

/// La nature d'un identifiant dans une clé de groupe ou de ligne distincte.
///
/// Un nœud et une arête de même numéro sont deux clés. Un identifiant lu dans une
/// colonne qui ne dit pas sa nature ([`ValueVector::nature`] rend `None`) rejoint celui
/// de même numéro, quel que soit l'ordre des lots : c'est [`Self::compatible`] qui
/// compare deux clés, et [`Self::retenir`] qui garde la nature dès qu'un lot la donne.
///
/// Elle ne compte pas dans le hachage : deux clés compatibles tombent dans la même case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NatureDeCle(pub(crate) Option<NatureId>);

impl NatureDeCle {
    /// Deux identifiants de même numéro peuvent-ils être la même entité ?
    pub(crate) fn compatible(self, autre: Self) -> bool {
        self.0.is_none() || autre.0.is_none() || self == autre
    }

    /// Prend la nature de `autre` si celle-ci n'est pas encore connue.
    pub(crate) fn retenir(&mut self, autre: Self) {
        self.0 = self.0.or(autre.0);
    }
}

impl std::hash::Hash for NatureDeCle {
    fn hash<H: std::hash::Hasher>(&self, _: &mut H) {}
}

/// Internal storage for vector data.
#[derive(Debug, Clone)]
enum VectorData {
    /// Boolean values.
    Bool(Vec<bool>),
    /// 64-bit integers.
    Int64(Vec<i64>),
    /// 64-bit floats.
    Float64(Vec<f64>),
    /// Strings (stored as ArcStr for cheap cloning).
    String(Vec<ArcStr>),
    /// Node IDs.
    NodeId(Vec<NodeId>),
    /// Edge IDs.
    EdgeId(Vec<EdgeId>),
    /// Generic values (fallback for complex types).
    Generic(Vec<Value>),
}

impl ValueVector {
    /// Creates a new empty generic vector.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(LogicalType::Any, DEFAULT_VECTOR_CAPACITY)
    }

    /// Creates a new empty vector with the given type.
    #[must_use]
    pub fn with_type(data_type: LogicalType) -> Self {
        Self::with_capacity(data_type, DEFAULT_VECTOR_CAPACITY)
    }

    /// Creates a vector from a slice of values.
    pub fn from_values(values: &[Value]) -> Self {
        let mut vec = Self::new();
        for value in values {
            vec.push_value(value.clone());
        }
        vec
    }

    /// Creates a new vector with the given capacity.
    #[must_use]
    pub fn with_capacity(data_type: LogicalType, capacity: usize) -> Self {
        let data = match &data_type {
            LogicalType::Bool => VectorData::Bool(Vec::with_capacity(capacity)),
            LogicalType::Int8 | LogicalType::Int16 | LogicalType::Int32 | LogicalType::Int64 => {
                VectorData::Int64(Vec::with_capacity(capacity))
            }
            LogicalType::Float32 | LogicalType::Float64 => {
                VectorData::Float64(Vec::with_capacity(capacity))
            }
            LogicalType::String => VectorData::String(Vec::with_capacity(capacity)),
            LogicalType::Node => VectorData::NodeId(Vec::with_capacity(capacity)),
            LogicalType::Edge => VectorData::EdgeId(Vec::with_capacity(capacity)),
            _ => VectorData::Generic(Vec::with_capacity(capacity)),
        };

        Self {
            data_type,
            data,
            len: 0,
            validity: None,
        }
    }

    /// Returns the data type of this vector.
    #[must_use]
    pub fn data_type(&self) -> &LogicalType {
        &self.data_type
    }

    /// Returns the number of entries in this vector.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns true if this vector is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns true if the value at index is null.
    #[must_use]
    pub fn is_null(&self, index: usize) -> bool {
        self.validity
            .as_ref()
            .map_or(false, |v| !v.get(index).copied().unwrap_or(true))
    }

    /// Sets the value at index to null.
    pub fn set_null(&mut self, index: usize) {
        if self.validity.is_none() {
            self.validity = Some(vec![true; index + 1]);
        }
        if let Some(validity) = &mut self.validity {
            if validity.len() <= index {
                validity.resize(index + 1, true);
            }
            validity[index] = false;
        }
    }

    /// Pushes a boolean value.
    ///
    /// Sur un vecteur d'un autre stockage (générique, ou typé autrement), la
    /// valeur passe par [`Self::push_value`] : elle n'est jamais abandonnée.
    /// Un push ignoré laissait la colonne plus courte que ses voisines, et la
    /// valeur ressortait NULL — c'est ainsi qu'un `count(*)` ou la longueur
    /// d'un chemin se perdaient dans la copie typée d'une jointure externe.
    pub fn push_bool(&mut self, value: bool) {
        if let VectorData::Bool(vec) = &mut self.data {
            vec.push(value);
            self.len += 1;
        } else {
            self.push_value(Value::Bool(value));
        }
    }

    /// Pushes an integer value.
    ///
    /// Sur un vecteur d'un autre stockage, voir [`Self::push_bool`].
    pub fn push_int64(&mut self, value: i64) {
        if let VectorData::Int64(vec) = &mut self.data {
            vec.push(value);
            self.len += 1;
        } else {
            self.push_value(Value::Int64(value));
        }
    }

    /// Pushes a float value.
    ///
    /// Sur un vecteur d'un autre stockage, voir [`Self::push_bool`].
    pub fn push_float64(&mut self, value: f64) {
        if let VectorData::Float64(vec) = &mut self.data {
            vec.push(value);
            self.len += 1;
        } else {
            self.push_value(Value::Float64(value));
        }
    }

    /// Pushes a string value.
    ///
    /// Sur un vecteur d'un autre stockage, voir [`Self::push_bool`].
    pub fn push_string(&mut self, value: impl Into<ArcStr>) {
        if let VectorData::String(vec) = &mut self.data {
            vec.push(value.into());
            self.len += 1;
        } else {
            self.push_value(Value::String(value.into()));
        }
    }

    /// Pushes a node ID.
    ///
    /// **La nature vient de la donnée, pas du type déclaré** (obrain#507) : un
    /// vecteur qui n'a encore reçu aucune valeur non nulle adopte le stockage
    /// d'identifiants de nœud, même déclaré `Any` ou `Edge`. S'il tient déjà
    /// autre chose, il passe au stockage générique et l'identifiant y est gardé
    /// comme entier : sa nature est perdue, jamais sa valeur.
    pub fn push_node_id(&mut self, value: NodeId) {
        if !matches!(self.data, VectorData::NodeId(_)) {
            if self.accepte_une_nature() {
                self.data = VectorData::NodeId(vec![NodeId::new(0); self.len]);
            } else {
                self.oublier_la_nature();
                self.push_value(Value::Int64(value.as_u64() as i64));
                return;
            }
        }
        if let VectorData::NodeId(vec) = &mut self.data {
            vec.push(value);
            self.len += 1;
        }
    }

    /// Pushes an edge ID.
    ///
    /// Mêmes règles que [`Self::push_node_id`], pour les arêtes.
    pub fn push_edge_id(&mut self, value: EdgeId) {
        if !matches!(self.data, VectorData::EdgeId(_)) {
            if self.accepte_une_nature() {
                self.data = VectorData::EdgeId(vec![EdgeId::new(0); self.len]);
            } else {
                self.oublier_la_nature();
                self.push_value(Value::Int64(value.as_u64() as i64));
                return;
            }
        }
        if let VectorData::EdgeId(vec) = &mut self.data {
            vec.push(value);
            self.len += 1;
        }
    }

    /// Pousse une valeur sortie d'une colonne de nature connue : un entier y
    /// redevient l'identifiant qu'il était. Toute autre valeur (NULL, nœud
    /// distant déjà matérialisé en carte) passe par [`Self::push_value`].
    ///
    /// Pour les opérateurs qui gardent leurs lignes hors des colonnes (clés de
    /// groupe) : ils retiennent [`Self::nature`] à la lecture et la rendent ici.
    pub fn push_avec_nature(&mut self, value: Value, nature: Option<NatureId>) {
        match (value, nature) {
            (Value::Int64(id), Some(NatureId::Noeud)) => self.push_node_id(NodeId::new(id as u64)),
            (Value::Int64(id), Some(NatureId::Arete)) => self.push_edge_id(EdgeId::new(id as u64)),
            (value, _) => self.push_value(value),
        }
    }

    /// La nature des identifiants que porte cette colonne, d'après son
    /// stockage ; `None` si elle ne porte pas d'identifiants typés.
    #[must_use]
    pub fn nature(&self) -> Option<NatureId> {
        match self.data {
            VectorData::NodeId(_) => Some(NatureId::Noeud),
            VectorData::EdgeId(_) => Some(NatureId::Arete),
            _ => None,
        }
    }

    /// La colonne peut-elle recevoir un identifiant de cette nature sans que lui, ou
    /// ceux qu'elle porte déjà, perdent la leur ? Non dès qu'elle porte une valeur
    /// d'une autre nature, ou sans nature.
    pub(crate) fn garde_la_nature(&self, nature: Option<NatureId>) -> bool {
        self.nature() == nature || (0..self.len).rev().all(|i| self.is_null(i))
    }

    /// Le vecteur peut-il encore prendre la nature d'un identifiant ? Oui tant
    /// qu'il n'a reçu aucune valeur, ou seulement des NULL (les premières lignes
    /// d'un `OPTIONAL MATCH` sans correspondance), et que son type déclaré n'est
    /// pas un scalaire.
    ///
    /// Le parcours part de la FIN : dans une colonne déjà mêlée, une valeur non
    /// nulle est toute proche, et la question ne relit pas la colonne à chaque
    /// poussée.
    fn accepte_une_nature(&self) -> bool {
        matches!(
            self.data,
            VectorData::Generic(_) | VectorData::NodeId(_) | VectorData::EdgeId(_)
        ) && (0..self.len).rev().all(|i| self.is_null(i))
    }

    /// Une colonne d'identifiants qui reçoit un identifiant de l'autre genre
    /// repasse au stockage générique : elle ne peut plus répondre pour toutes ses
    /// lignes. Les autres stockages ne changent pas.
    fn oublier_la_nature(&mut self) {
        if self.nature().is_some() {
            self.promote_to_generic();
        }
    }

    /// Pushes a generic value.
    pub fn push_value(&mut self, value: Value) {
        // Handle null values specially - push a default and mark as null
        if matches!(value, Value::Null) {
            match &mut self.data {
                VectorData::Bool(vec) => vec.push(false),
                VectorData::Int64(vec) => vec.push(0),
                VectorData::Float64(vec) => vec.push(0.0),
                VectorData::String(vec) => vec.push("".into()),
                VectorData::NodeId(vec) => vec.push(NodeId::new(0)),
                VectorData::EdgeId(vec) => vec.push(EdgeId::new(0)),
                VectorData::Generic(vec) => vec.push(Value::Null),
            }
            self.len += 1;
            self.set_null(self.len - 1);
            return;
        }

        match (&mut self.data, &value) {
            (VectorData::Bool(vec), Value::Bool(b)) => vec.push(*b),
            (VectorData::Int64(vec), Value::Int64(i)) => vec.push(*i),
            (VectorData::Float64(vec), Value::Float64(f)) => vec.push(*f),
            (VectorData::String(vec), Value::String(s)) => vec.push(s.clone()),
            // Handle Int64 -> NodeId conversion (from get_value roundtrip).
            //
            // Un entier sans nature ne prend que celle que la colonne DÉCLARE. Dans
            // une colonne `Any` qui a pris la nature de ses premières valeurs, il
            // peut être un simple entier, ou un identifiant de l'autre genre : la
            // colonne redevient générique (branche finale) plutôt que de l'inventer.
            (VectorData::NodeId(vec), Value::Int64(i)) if self.data_type == LogicalType::Node => {
                vec.push(NodeId::new(*i as u64));
            }
            // Handle Int64 -> EdgeId conversion (from get_value roundtrip)
            (VectorData::EdgeId(vec), Value::Int64(i)) if self.data_type == LogicalType::Edge => {
                vec.push(EdgeId::new(*i as u64));
            }
            (VectorData::Generic(vec), _) => vec.push(value),
            _ => {
                // Le type de la valeur n'est pas celui du vecteur. Pousser une
                // valeur par défaut (0, "") PERDAIT la valeur sans avertir :
                // un `Float64` passé à travers un opérateur qui déclarait sa
                // colonne `Node` (`WITH …, avg(x) AS m MERGE (a)-[r]->(b)
                // SET r.p = m`) ressortait `0`. Le vecteur passe à la
                // représentation générique, qui garde toutes les valeurs.
                self.promote_to_generic();
                if let VectorData::Generic(vec) = &mut self.data {
                    vec.push(value);
                }
            }
        }
        self.len += 1;
    }

    /// Gets a boolean value at index.
    #[must_use]
    pub fn get_bool(&self, index: usize) -> Option<bool> {
        if self.is_null(index) {
            return None;
        }
        if let VectorData::Bool(vec) = &self.data {
            vec.get(index).copied()
        } else {
            None
        }
    }

    /// Gets an integer value at index.
    #[must_use]
    pub fn get_int64(&self, index: usize) -> Option<i64> {
        if self.is_null(index) {
            return None;
        }
        if let VectorData::Int64(vec) = &self.data {
            vec.get(index).copied()
        } else {
            None
        }
    }

    /// Gets a float value at index.
    #[must_use]
    pub fn get_float64(&self, index: usize) -> Option<f64> {
        if self.is_null(index) {
            return None;
        }
        if let VectorData::Float64(vec) = &self.data {
            vec.get(index).copied()
        } else {
            None
        }
    }

    /// Gets a string value at index.
    #[must_use]
    pub fn get_string(&self, index: usize) -> Option<&str> {
        if self.is_null(index) {
            return None;
        }
        if let VectorData::String(vec) = &self.data {
            vec.get(index).map(|s| s.as_ref())
        } else {
            None
        }
    }

    /// Gets a node ID at index.
    #[must_use]
    pub fn get_node_id(&self, index: usize) -> Option<NodeId> {
        if self.is_null(index) {
            return None;
        }
        match &self.data {
            VectorData::NodeId(vec) => vec.get(index).copied(),
            // Handle Generic vectors that contain node IDs stored as Int64
            VectorData::Generic(vec) => match vec.get(index) {
                Some(Value::Int64(i)) => Some(NodeId::new(*i as u64)),
                _ => None,
            },
            _ => None,
        }
    }

    /// Une colonne faite des lignes `lignes` de celle-ci, dans cet ordre : même stockage, mêmes
    /// NULL.
    ///
    /// # Panics
    ///
    /// Une ligne au-delà de [`Self::len`].
    #[must_use]
    pub fn prendre(&self, lignes: &[usize]) -> Self {
        fn choisir<T: Clone>(valeurs: &[T], lignes: &[usize]) -> Vec<T> {
            lignes.iter().map(|&l| valeurs[l].clone()).collect()
        }
        Self {
            data: match &self.data {
                VectorData::Bool(v) => VectorData::Bool(choisir(v, lignes)),
                VectorData::Int64(v) => VectorData::Int64(choisir(v, lignes)),
                VectorData::Float64(v) => VectorData::Float64(choisir(v, lignes)),
                VectorData::String(v) => VectorData::String(choisir(v, lignes)),
                VectorData::NodeId(v) => VectorData::NodeId(choisir(v, lignes)),
                VectorData::EdgeId(v) => VectorData::EdgeId(choisir(v, lignes)),
                VectorData::Generic(v) => VectorData::Generic(choisir(v, lignes)),
            },
            validity: (self.validity.as_ref())
                .map(|_| lignes.iter().map(|&l| !self.is_null(l)).collect()),
            data_type: self.data_type.clone(),
            len: lignes.len(),
        }
    }

    /// Gets an edge ID at index.
    #[must_use]
    pub fn get_edge_id(&self, index: usize) -> Option<EdgeId> {
        if self.is_null(index) {
            return None;
        }
        match &self.data {
            VectorData::EdgeId(vec) => vec.get(index).copied(),
            // Handle Generic vectors that contain edge IDs stored as Int64
            VectorData::Generic(vec) => match vec.get(index) {
                Some(Value::Int64(i)) => Some(EdgeId::new(*i as u64)),
                _ => None,
            },
            _ => None,
        }
    }

    /// Gets a value at index as a generic Value.
    #[must_use]
    pub fn get_value(&self, index: usize) -> Option<Value> {
        if self.is_null(index) {
            return Some(Value::Null);
        }

        match &self.data {
            VectorData::Bool(vec) => vec.get(index).map(|&v| Value::Bool(v)),
            VectorData::Int64(vec) => vec.get(index).map(|&v| Value::Int64(v)),
            VectorData::Float64(vec) => vec.get(index).map(|&v| Value::Float64(v)),
            VectorData::String(vec) => vec.get(index).map(|v| Value::String(v.clone())),
            VectorData::NodeId(vec) => vec.get(index).map(|&v| Value::Int64(v.as_u64() as i64)),
            VectorData::EdgeId(vec) => vec.get(index).map(|&v| Value::Int64(v.as_u64() as i64)),
            VectorData::Generic(vec) => vec.get(index).cloned(),
        }
    }

    /// Convertit le stockage en `Generic`, sans perdre une valeur (les lignes
    /// nulles restent nulles). Sans effet si le vecteur l'est déjà.
    fn promote_to_generic(&mut self) {
        if matches!(self.data, VectorData::Generic(_)) {
            return;
        }
        let valeurs: Vec<Value> = (0..self.len)
            .map(|i| self.get_value(i).unwrap_or(Value::Null))
            .collect();
        self.data = VectorData::Generic(valeurs);
    }

    /// Alias for get_value.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<Value> {
        self.get_value(index)
    }

    /// Alias for push_value.
    pub fn push(&mut self, value: Value) {
        self.push_value(value);
    }

    /// Returns a slice of the underlying boolean data.
    #[must_use]
    pub fn as_bool_slice(&self) -> Option<&[bool]> {
        if let VectorData::Bool(vec) = &self.data {
            Some(vec)
        } else {
            None
        }
    }

    /// Returns a slice of the underlying integer data.
    #[must_use]
    pub fn as_int64_slice(&self) -> Option<&[i64]> {
        if let VectorData::Int64(vec) = &self.data {
            Some(vec)
        } else {
            None
        }
    }

    /// Returns a slice of the underlying float data.
    #[must_use]
    pub fn as_float64_slice(&self) -> Option<&[f64]> {
        if let VectorData::Float64(vec) = &self.data {
            Some(vec)
        } else {
            None
        }
    }

    /// Returns a slice of the underlying node ID data.
    #[must_use]
    pub fn as_node_id_slice(&self) -> Option<&[NodeId]> {
        if let VectorData::NodeId(vec) = &self.data {
            Some(vec)
        } else {
            None
        }
    }

    /// Returns a slice of the underlying edge ID data.
    #[must_use]
    pub fn as_edge_id_slice(&self) -> Option<&[EdgeId]> {
        if let VectorData::EdgeId(vec) = &self.data {
            Some(vec)
        } else {
            None
        }
    }

    /// Returns the logical type of this vector.
    #[must_use]
    pub fn logical_type(&self) -> LogicalType {
        self.data_type.clone()
    }

    /// Copies a row from this vector to the destination vector.
    ///
    /// C'est LA façon de recopier une colonne : un identifiant y garde sa nature
    /// (voir [`NatureId`]), ce que `get_value` puis `push_value` ne font pas.
    ///
    /// Exactement UNE valeur est poussée par appel. Une ligne au-delà de la fin
    /// de cette colonne donne NULL : la destination reste alignée sur ses
    /// voisines.
    pub fn copy_row_to(&self, row: usize, dest: &mut ValueVector) {
        if row >= self.len || self.is_null(row) {
            dest.push_value(Value::Null);
            return;
        }

        match &self.data {
            VectorData::Bool(vec) => {
                if let Some(&v) = vec.get(row) {
                    dest.push_bool(v);
                }
            }
            VectorData::Int64(vec) => {
                if let Some(&v) = vec.get(row) {
                    dest.push_int64(v);
                }
            }
            VectorData::Float64(vec) => {
                if let Some(&v) = vec.get(row) {
                    dest.push_float64(v);
                }
            }
            VectorData::String(vec) => {
                if let Some(v) = vec.get(row) {
                    dest.push_string(v.clone());
                }
            }
            VectorData::NodeId(vec) => {
                if let Some(&v) = vec.get(row) {
                    dest.push_node_id(v);
                }
            }
            VectorData::EdgeId(vec) => {
                if let Some(&v) = vec.get(row) {
                    dest.push_edge_id(v);
                }
            }
            VectorData::Generic(vec) => {
                if let Some(v) = vec.get(row) {
                    dest.push_value(v.clone());
                }
            }
        }
    }

    /// Les lignes `a` et `b` portent-elles la même valeur, de même nature ?
    #[must_use]
    pub fn lignes_egales(&self, a: usize, b: usize) -> bool {
        if self.is_null(a) || self.is_null(b) {
            return self.is_null(a) && self.is_null(b);
        }
        match &self.data {
            VectorData::Bool(v) => v.get(a) == v.get(b),
            VectorData::Int64(v) => v.get(a) == v.get(b),
            VectorData::Float64(v) => {
                v.get(a).map(|x| x.to_bits()) == v.get(b).map(|x| x.to_bits())
            }
            VectorData::String(v) => v.get(a) == v.get(b),
            VectorData::NodeId(v) => v.get(a) == v.get(b),
            VectorData::EdgeId(v) => v.get(a) == v.get(b),
            VectorData::Generic(v) => v.get(a) == v.get(b),
        }
    }

    /// Clears all data from this vector.
    pub fn clear(&mut self) {
        match &mut self.data {
            VectorData::Bool(vec) => vec.clear(),
            VectorData::Int64(vec) => vec.clear(),
            VectorData::Float64(vec) => vec.clear(),
            VectorData::String(vec) => vec.clear(),
            VectorData::NodeId(vec) => vec.clear(),
            VectorData::EdgeId(vec) => vec.clear(),
            VectorData::Generic(vec) => vec.clear(),
        }
        self.len = 0;
        self.validity = None;
    }
}

impl Default for ValueVector {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_int64_vector() {
        let mut vec = ValueVector::with_type(LogicalType::Int64);

        vec.push_int64(1);
        vec.push_int64(2);
        vec.push_int64(3);

        assert_eq!(vec.len(), 3);
        assert_eq!(vec.get_int64(0), Some(1));
        assert_eq!(vec.get_int64(1), Some(2));
        assert_eq!(vec.get_int64(2), Some(3));
    }

    #[test]
    fn test_string_vector() {
        let mut vec = ValueVector::with_type(LogicalType::String);

        vec.push_string("hello");
        vec.push_string("world");

        assert_eq!(vec.len(), 2);
        assert_eq!(vec.get_string(0), Some("hello"));
        assert_eq!(vec.get_string(1), Some("world"));
    }

    #[test]
    fn test_null_values() {
        let mut vec = ValueVector::with_type(LogicalType::Int64);

        vec.push_int64(1);
        vec.push_int64(2);
        vec.push_int64(3);

        assert!(!vec.is_null(1));
        vec.set_null(1);
        assert!(vec.is_null(1));

        assert_eq!(vec.get_int64(0), Some(1));
        assert_eq!(vec.get_int64(1), None); // Null
        assert_eq!(vec.get_int64(2), Some(3));
    }

    #[test]
    fn test_get_value() {
        let mut vec = ValueVector::with_type(LogicalType::Int64);
        vec.push_int64(42);

        let value = vec.get_value(0);
        assert_eq!(value, Some(Value::Int64(42)));
    }

    #[test]
    fn test_slice_access() {
        let mut vec = ValueVector::with_type(LogicalType::Int64);
        vec.push_int64(1);
        vec.push_int64(2);
        vec.push_int64(3);

        let slice = vec.as_int64_slice().unwrap();
        assert_eq!(slice, &[1, 2, 3]);
    }

    #[test]
    fn test_clear() {
        let mut vec = ValueVector::with_type(LogicalType::Int64);
        vec.push_int64(1);
        vec.push_int64(2);

        vec.clear();

        assert!(vec.is_empty(), "résultat attendu vide");
        assert_eq!(vec.len(), 0);
    }

    #[test]
    fn une_valeur_d_un_autre_type_n_est_pas_perdue() {
        // Colonne déclarée `Node` : un entier (id) s'y range en NodeId, un
        // flottant ou un texte ne doivent pas devenir 0.
        let mut v = ValueVector::with_type(LogicalType::Node);
        v.push_value(Value::Int64(7));
        v.push_value(Value::Float64(2000.5));
        v.push_value(Value::String("x".into()));
        v.push_value(Value::Null);
        assert_eq!(v.len(), 4);
        assert_eq!(v.get_value(0), Some(Value::Int64(7)));
        assert_eq!(v.get_value(1), Some(Value::Float64(2000.5)));
        assert_eq!(v.get_value(2), Some(Value::String("x".into())));
        assert_eq!(v.get_value(3), Some(Value::Null));
        // Un id déjà rangé reste lisible comme id après la promotion.
        assert_eq!(v.get_node_id(0), Some(NodeId::new(7)));
    }

    #[test]
    fn un_push_type_dans_un_vecteur_generique_garde_la_valeur() {
        // Colonne déclarée `Any` : chacun de ces pushs était ignoré, et la
        // colonne restait vide à côté de voisines pleines.
        let mut v = ValueVector::with_type(LogicalType::Any);
        v.push_int64(7);
        v.push_bool(true);
        v.push_float64(2.5);
        v.push_string("x");
        assert_eq!(v.len(), 4);
        assert_eq!(v.get_value(0), Some(Value::Int64(7)));
        assert_eq!(v.get_value(1), Some(Value::Bool(true)));
        assert_eq!(v.get_value(2), Some(Value::Float64(2.5)));
        assert_eq!(v.get_value(3), Some(Value::String("x".into())));
    }

    #[test]
    fn un_push_type_dans_un_vecteur_d_un_autre_type_garde_la_valeur() {
        // Le vecteur passe au stockage générique ; ce qu'il tenait déjà reste.
        let mut textes = ValueVector::with_type(LogicalType::String);
        textes.push_string("a");
        textes.push_int64(3);
        textes.push_bool(false);
        textes.push_float64(1.5);
        assert_eq!(textes.len(), 4);
        assert_eq!(textes.get_value(0), Some(Value::String("a".into())));
        assert_eq!(textes.get_value(1), Some(Value::Int64(3)));
        assert_eq!(textes.get_value(2), Some(Value::Bool(false)));
        assert_eq!(textes.get_value(3), Some(Value::Float64(1.5)));

        let mut entiers = ValueVector::with_type(LogicalType::Int64);
        entiers.push_int64(1);
        entiers.push_string("b");
        assert_eq!(entiers.len(), 2);
        assert_eq!(entiers.get_value(0), Some(Value::Int64(1)));
        assert_eq!(entiers.get_value(1), Some(Value::String("b".into())));

        // Un entier poussé dans une colonne d'identifiants y reste un identifiant.
        let mut aretes = ValueVector::with_type(LogicalType::Edge);
        aretes.push_int64(9);
        assert_eq!(aretes.len(), 1);
        assert_eq!(aretes.get_edge_id(0), Some(EdgeId::new(9)));
    }

    #[test]
    fn la_copie_typee_vers_une_colonne_generique_ne_perd_aucune_ligne() {
        // Le chemin de la jointure externe : une source typée (longueur de
        // chemin, `count(*)`), une destination déclarée `Any`.
        let mut entiers = ValueVector::with_type(LogicalType::Int64);
        entiers.push_int64(1);
        entiers.push_value(Value::Null);
        entiers.push_int64(3);
        let mut textes = ValueVector::with_type(LogicalType::String);
        textes.push_string("a");
        textes.push_value(Value::Null);
        textes.push_string("c");
        let mut booleens = ValueVector::with_type(LogicalType::Bool);
        booleens.push_bool(true);
        booleens.push_value(Value::Null);
        booleens.push_bool(false);
        let mut flottants = ValueVector::with_type(LogicalType::Float64);
        flottants.push_float64(0.5);
        flottants.push_value(Value::Null);
        flottants.push_float64(1.5);

        for source in [&entiers, &textes, &booleens, &flottants] {
            let mut destination = ValueVector::with_type(LogicalType::Any);
            for ligne in 0..3 {
                source.copy_row_to(ligne, &mut destination);
            }
            assert_eq!(destination.len(), 3, "une ligne copiée par ligne lue");
            for ligne in 0..3 {
                assert_eq!(destination.get_value(ligne), source.get_value(ligne));
            }
        }
    }

    #[test]
    fn un_identifiant_donne_sa_nature_a_un_vecteur_encore_sans_valeur() {
        // Déclaré `Any`, `Edge` ou `Node` : la donnée décide, y compris après des NULL.
        for declare in [LogicalType::Any, LogicalType::Edge, LogicalType::Node] {
            let mut v = ValueVector::with_type(declare.clone());
            v.push_value(Value::Null);
            v.push_node_id(NodeId::new(4));
            assert_eq!(v.nature(), Some(NatureId::Noeud), "{declare:?}");
            assert_eq!(v.len(), 2);
            assert_eq!(v.get_value(0), Some(Value::Null));
            assert_eq!(
                (v.get_node_id(1), v.get_edge_id(1)),
                (Some(NodeId::new(4)), None)
            );

            let mut v = ValueVector::with_type(declare.clone());
            v.push_value(Value::Null);
            v.push_edge_id(EdgeId::new(4));
            assert_eq!(v.nature(), Some(NatureId::Arete), "{declare:?}");
            assert_eq!(v.get_value(0), Some(Value::Null));
            assert_eq!(
                (v.get_node_id(1), v.get_edge_id(1)),
                (None, Some(EdgeId::new(4)))
            );
            // Le type déclaré, lui, ne change pas : il sort dans le résultat.
            assert_eq!(v.data_type(), &declare);
        }
    }

    #[test]
    fn un_identifiant_dans_un_vecteur_deja_occupe_garde_sa_valeur() {
        // Nœuds et arêtes mêlés, ou un nœud distant matérialisé en carte : la nature
        // se perd, la valeur jamais, et la colonne reste alignée.
        let mut mele = ValueVector::with_type(LogicalType::Any);
        mele.push_node_id(NodeId::new(1));
        mele.push_edge_id(EdgeId::new(2));
        mele.push_node_id(NodeId::new(3));
        assert_eq!(mele.nature(), None);
        assert_eq!(mele.len(), 3);
        for (rang, id) in [1, 2, 3].into_iter().enumerate() {
            assert_eq!(mele.get_value(rang), Some(Value::Int64(id)));
        }

        let mut aretes = ValueVector::with_type(LogicalType::Edge);
        aretes.push_edge_id(EdgeId::new(5));
        aretes.push_node_id(NodeId::new(6));
        assert_eq!(aretes.nature(), None);
        assert_eq!(aretes.get_value(0), Some(Value::Int64(5)));
        assert_eq!(aretes.get_value(1), Some(Value::Int64(6)));

        // Un entier SANS nature : il prend celle que la colonne déclare, jamais celle
        // que ses voisines lui ont donnée.
        let mut declaree = ValueVector::with_type(LogicalType::Edge);
        declaree.push_edge_id(EdgeId::new(5));
        declaree.push_value(Value::Int64(6));
        assert_eq!(declaree.nature(), Some(NatureId::Arete));
        assert_eq!(declaree.get_edge_id(1), Some(EdgeId::new(6)));
        let mut adoptee = ValueVector::with_type(LogicalType::Any);
        adoptee.push_edge_id(EdgeId::new(5));
        adoptee.push_value(Value::Int64(6));
        assert_eq!(adoptee.nature(), None);
        assert_eq!(adoptee.get_value(0), Some(Value::Int64(5)));
        assert_eq!(adoptee.get_value(1), Some(Value::Int64(6)));

        // Un type scalaire déclaré ne devient jamais une colonne d'identifiants.
        for declare in [LogicalType::Int64, LogicalType::String] {
            let mut v = ValueVector::with_type(declare);
            v.push_node_id(NodeId::new(7));
            v.push_edge_id(EdgeId::new(8));
            assert_eq!(v.nature(), None);
            assert_eq!(v.get_value(0), Some(Value::Int64(7)));
            assert_eq!(v.get_value(1), Some(Value::Int64(8)));
        }
    }

    #[test]
    fn push_avec_nature_ne_change_que_les_entiers() {
        let mut v = ValueVector::with_type(LogicalType::Any);
        v.push_avec_nature(Value::Null, Some(NatureId::Arete));
        v.push_avec_nature(Value::Int64(9), Some(NatureId::Arete));
        assert_eq!(v.nature(), Some(NatureId::Arete));
        assert_eq!(v.get_value(0), Some(Value::Null));

        let mut noeuds = ValueVector::with_type(LogicalType::Any);
        noeuds.push_avec_nature(Value::Int64(9), Some(NatureId::Noeud));
        assert_eq!(noeuds.nature(), Some(NatureId::Noeud));

        let mut entiers = ValueVector::with_type(LogicalType::Any);
        entiers.push_avec_nature(Value::Int64(9), None);
        entiers.push_avec_nature(Value::String("x".into()), Some(NatureId::Noeud));
        assert_eq!(entiers.nature(), None);
        assert_eq!(entiers.get_value(1), Some(Value::String("x".into())));
    }

    #[test]
    fn copier_une_ligne_absente_pousse_null() {
        let mut source = ValueVector::with_type(LogicalType::Edge);
        source.push_edge_id(EdgeId::new(1));
        let mut destination = ValueVector::with_type(LogicalType::Any);
        source.copy_row_to(7, &mut destination);
        source.copy_row_to(0, &mut destination);
        assert_eq!(destination.len(), 2, "une valeur poussée par copie");
        assert_eq!(destination.get_value(0), Some(Value::Null));
        assert_eq!(destination.get_edge_id(1), Some(EdgeId::new(1)));
    }
}
