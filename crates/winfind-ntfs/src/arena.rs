//! Arena compacta de entradas de arquivos/pastas com reconstrução lazy de caminhos.
//!
//! Projetada para manter ~500k arquivos bem abaixo de 50 MB de RAM e permitir
//! varredura em < 5 ms usando filtro de bits de 24 bits embutido no padding de `Entry`
//! (zero bytes adicionais de RAM) + cancelamento cooperativo.

use std::path::PathBuf;

use rustc_hash::FxHashMap;
use winfind_core::{
    Action, CancelToken, IconKey, ItemKind, ParsedQuery, QueryMode, SearchItem,
    fast_subsequence_match, fold_str, fuzzy_match, fuzzy_match_terms,
};

pub const FLAG_IS_DIR: u8 = 0b0000_0001;
pub const FLAG_DELETED: u8 = 0b0000_0010;

/// Máscara dos 48 bits inferiores do `FileReferenceNumber` (índice MFT).
pub const MFT_RECORD_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
/// Índice MFT do diretório raiz (`X:\`) em volumes NTFS.
pub const NTFS_ROOT_MFT_INDEX: u64 = 5;
/// Registros MFT reservados do sistema NTFS (0..23: `$MFT`, `$LogFile`, `$Extend`, etc.; exceto raiz 5).
pub const NTFS_RESERVED_MFT_LIMIT: u64 = 24;
/// Profundidade máxima percorrida na árvore de diretórios (consistente em busca e reconstrução).
const MAX_PATH_DEPTH: usize = 64;
/// Limiar de bytes mortos para compactação automática da `name_arena`.
const COMPACT_MIN_ARENA_BYTES: usize = 4 * 1024 * 1024;

/// Entrada compacta de 32 bytes na tabela do volume.
/// Os 3 bytes que seriam padding guardam uma máscara de 24 bits dos caracteres do nome,
/// evitando acessar `name_arena` para >90% das entradas na varredura linear.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Entry {
    pub file_ref: u64,
    pub parent_ref: u64,
    pub name_offset: u32,
    pub folded_offset: u32,
    pub name_len: u16,
    pub folded_len: u16,
    pub flags: u8,
    pub char_mask: [u8; 3],
}

const _: () = assert!(size_of::<Entry>() == 32);

impl Entry {
    #[inline]
    pub fn is_dir(&self) -> bool {
        (self.flags & FLAG_IS_DIR) != 0
    }

    #[inline]
    pub fn is_deleted(&self) -> bool {
        (self.flags & FLAG_DELETED) != 0
    }

    #[inline]
    pub fn mask_u32(&self) -> u32 {
        u32::from(self.char_mask[0])
            | (u32::from(self.char_mask[1]) << 8)
            | (u32::from(self.char_mask[2]) << 16)
    }
}

#[inline]
fn compute_char_mask(folded: &[u8]) -> u32 {
    let mut mask = 0u32;
    for &b in folded {
        let bit = match b {
            b'a'..=b'x' => u32::from(b - b'a'),
            b'y' => 22,
            b'z' => 23,
            b'0'..=b'9' => u32::from(b - b'0') + 14,
            _ => u32::from(b) % 24,
        };
        mask |= 1u32 << bit;
    }
    mask
}

#[inline]
fn encode_mask_bytes(mask: u32) -> [u8; 3] {
    [
        (mask & 0xFF) as u8,
        ((mask >> 8) & 0xFF) as u8,
        ((mask >> 16) & 0xFF) as u8,
    ]
}

/// Índice compacto de um único volume NTFS (ou raiz de fallback).
pub struct VolumeIndex {
    /// Prefixo raiz do volume (ex.: `"C:"` para NTFS ou `""` para fallback com raízes absolutas).
    pub root_prefix: String,
    /// Prefixo raiz já normalizado (`fold_str`) para matching multi-termo com letra de unidade (`C:`, `D:`).
    root_prefix_folded: String,
    /// Máscara de bits do `root_prefix_folded`.
    root_prefix_mask: u32,
    /// Etiqueta curta do volume (ex.: `"C:"`).
    pub label: String,
    /// Arena UTF-8 única: armazena nomes originais e (somente quando diferente) versões folded.
    name_arena: Vec<u8>,
    /// Estimativa de bytes atualmente referenciados por entradas vivas em `name_arena`.
    live_arena_bytes: usize,
    /// Tabela linear densa de entradas (32 bytes cada, amigável ao prefetcher da CPU).
    entries: Vec<Entry>,
    /// Slots recicláveis liberados por [`Self::remove`] (evita crescimento infinito de tombstones).
    free_slots: Vec<u32>,
    /// Mapa `file_ref -> índice em entries` (O(1) para reconstrução lazy e eventos USN).
    ref_to_idx: FxHashMap<u64, u32>,
    /// Links adicionais para arquivos NTFS com múltiplos hardlinks (`file_ref -> índices extras`).
    extra_links: FxHashMap<u64, Vec<u32>>,
    /// Contagem de entradas vivas (excluindo tombstones deletados).
    live_count: usize,
    /// Último USN conhecido (0 para volumes de fallback).
    pub last_usn: i64,
    pub journal_id: u64,
    /// `true` para volumes NTFS reais (raiz = MFT record 5); `false` para índice de fallback.
    pub is_ntfs: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AncestorClass {
    ExcludedOrOrphan,
    Deprioritized { depth: usize },
    Normal { depth: usize },
}

impl VolumeIndex {
    pub fn with_capacity(label: String, root_prefix: String, is_ntfs: bool, cap: usize) -> Self {
        let root_prefix_folded = fold_str(&root_prefix);
        let root_prefix_mask = compute_char_mask(root_prefix_folded.as_bytes());
        Self {
            root_prefix,
            root_prefix_folded,
            root_prefix_mask,
            label,
            name_arena: Vec::with_capacity(cap.saturating_mul(22)),
            live_arena_bytes: 0,
            entries: Vec::with_capacity(cap),
            free_slots: Vec::new(),
            ref_to_idx: FxHashMap::with_capacity_and_hasher(cap, Default::default()),
            extra_links: FxHashMap::default(),
            live_count: 0,
            last_usn: 0,
            journal_id: 0,
            is_ntfs,
        }
    }

    #[inline]
    pub fn live_len(&self) -> usize {
        self.live_count
    }

    #[inline]
    pub fn raw_len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub fn arena_len(&self) -> usize {
        self.name_arena.len()
    }

    /// Estimativa fiel do consumo de memória heap deste índice em bytes.
    pub fn memory_bytes(&self) -> usize {
        let entries_mem = self.entries.capacity() * size_of::<Entry>();
        let arena_mem = self.name_arena.capacity();
        // hashbrown usa ~17 bytes por bucket em média (8B key + 4B val + 4B pad + 1B ctrl).
        let map_mem = self.ref_to_idx.capacity() * 17;
        let free_mem = self.free_slots.capacity() * size_of::<u32>();
        let extra_mem = self.extra_links.capacity() * 32;
        entries_mem + arena_mem + map_mem + free_mem + extra_mem
    }

    /// Libera folga de alocação após a carga inicial da MFT.
    pub fn shrink_to_fit(&mut self) {
        self.entries.shrink_to_fit();
        self.name_arena.shrink_to_fit();
        self.ref_to_idx.shrink_to_fit();
        self.free_slots.shrink_to_fit();
        self.extra_links.shrink_to_fit();
    }

    #[inline]
    fn entry_arena_bytes(entry: &Entry) -> usize {
        if entry.name_offset == entry.folded_offset {
            usize::from(entry.name_len)
        } else {
            usize::from(entry.name_len) + usize::from(entry.folded_len)
        }
    }

    fn alloc_entry(&mut self, entry: Entry) -> Option<u32> {
        if let Some(idx) = self.free_slots.pop() {
            self.entries[idx as usize] = entry;
            return Some(idx);
        }
        let idx = u32::try_from(self.entries.len()).ok()?;
        self.entries.push(entry);
        Some(idx)
    }

    fn mark_entry_deleted(&mut self, idx: u32) {
        if let Some(entry) = self.entries.get_mut(idx as usize)
            && !entry.is_deleted()
        {
            let freed = Self::entry_arena_bytes(entry);
            entry.flags |= FLAG_DELETED;
            self.live_count = self.live_count.saturating_sub(1);
            self.live_arena_bytes = self.live_arena_bytes.saturating_sub(freed);
            self.free_slots.push(idx);
        }
    }

    /// Compacta a `name_arena` descartando nomes órfãos de entradas renomeadas ou deletadas.
    pub fn compact_arena(&mut self) {
        let mut new_arena = Vec::with_capacity(self.live_arena_bytes.max(1024));
        let mut live_bytes = 0usize;
        for entry in &mut self.entries {
            if entry.is_deleted() {
                continue;
            }
            let same_slice = entry.name_offset == entry.folded_offset;
            let n_start = entry.name_offset as usize;
            let n_end = n_start + usize::from(entry.name_len);
            let new_name_off = new_arena.len() as u32;
            new_arena.extend_from_slice(&self.name_arena[n_start..n_end]);
            live_bytes += usize::from(entry.name_len);

            if same_slice {
                entry.name_offset = new_name_off;
                entry.folded_offset = new_name_off;
            } else {
                let f_start = entry.folded_offset as usize;
                let f_end = f_start + usize::from(entry.folded_len);
                let new_folded_off = new_arena.len() as u32;
                new_arena.extend_from_slice(&self.name_arena[f_start..f_end]);
                live_bytes += usize::from(entry.folded_len);
                entry.name_offset = new_name_off;
                entry.folded_offset = new_folded_off;
            }
        }
        self.name_arena = new_arena;
        self.live_arena_bytes = live_bytes;
    }

    fn compact_if_needed(&mut self) {
        if self.name_arena.len() >= COMPACT_MIN_ARENA_BYTES
            && self.live_arena_bytes.saturating_mul(100) < self.name_arena.len().saturating_mul(65)
        {
            self.compact_arena();
        }
    }

    /// Adiciona ou atualiza uma entrada na arena compacta (sem duplicar nome quando inalterado).
    pub fn upsert(&mut self, file_ref: u64, parent_ref: u64, name: &str, is_dir: bool) {
        if name.is_empty() || name.len() > u16::MAX as usize {
            return;
        }
        let flags = if is_dir { FLAG_IS_DIR } else { 0 };

        if let Some(&idx) = self.ref_to_idx.get(&file_ref) {
            let existing = self.entries[idx as usize];
            if !existing.is_deleted() && self.name_str(&existing) == name {
                // Mesmo nome: evita gravar duplicata na `name_arena`.
                if existing.parent_ref == parent_ref && existing.flags == flags {
                    return;
                }
                let entry = &mut self.entries[idx as usize];
                entry.parent_ref = parent_ref;
                entry.flags = flags;
                return;
            }

            let Some((name_offset, name_len, folded_offset, folded_len, char_mask)) =
                self.push_name(name)
            else {
                return;
            };
            let entry = &mut self.entries[idx as usize];
            if entry.is_deleted() {
                self.live_count += 1;
            } else {
                self.live_arena_bytes = self
                    .live_arena_bytes
                    .saturating_sub(Self::entry_arena_bytes(entry));
            }
            entry.parent_ref = parent_ref;
            entry.name_offset = name_offset;
            entry.folded_offset = folded_offset;
            entry.name_len = name_len;
            entry.folded_len = folded_len;
            entry.flags = flags;
            entry.char_mask = char_mask;
            self.live_arena_bytes += Self::entry_arena_bytes(entry);
            self.compact_if_needed();
            return;
        }

        let Some((name_offset, name_len, folded_offset, folded_len, char_mask)) =
            self.push_name(name)
        else {
            return;
        };
        let new_entry = Entry {
            file_ref,
            parent_ref,
            name_offset,
            folded_offset,
            name_len,
            folded_len,
            flags,
            char_mask,
        };
        let added_bytes = Self::entry_arena_bytes(&new_entry);
        let Some(idx) = self.alloc_entry(new_entry) else {
            return;
        };
        self.ref_to_idx.insert(file_ref, idx);
        self.live_count += 1;
        self.live_arena_bytes += added_bytes;
    }

    /// Adiciona um hardlink adicional para `file_ref` sem sobrescrever o link principal existente.
    pub fn upsert_hardlink(&mut self, file_ref: u64, parent_ref: u64, name: &str, is_dir: bool) {
        if name.is_empty() || name.len() > u16::MAX as usize {
            return;
        }
        let Some(&primary_idx) = self.ref_to_idx.get(&file_ref) else {
            self.upsert(file_ref, parent_ref, name, is_dir);
            return;
        };

        let primary = self.entries[primary_idx as usize];
        if !primary.is_deleted()
            && primary.parent_ref == parent_ref
            && self.name_str(&primary) == name
        {
            return;
        }
        if let Some(extras) = self.extra_links.get(&file_ref) {
            for &idx in extras {
                let e = self.entries[idx as usize];
                if !e.is_deleted() && e.parent_ref == parent_ref && self.name_str(&e) == name {
                    return;
                }
            }
        }

        let Some((name_offset, name_len, folded_offset, folded_len, char_mask)) =
            self.push_name(name)
        else {
            return;
        };
        let flags = if is_dir { FLAG_IS_DIR } else { 0 };
        let new_entry = Entry {
            file_ref,
            parent_ref,
            name_offset,
            folded_offset,
            name_len,
            folded_len,
            flags,
            char_mask,
        };
        let added_bytes = Self::entry_arena_bytes(&new_entry);
        let Some(idx) = self.alloc_entry(new_entry) else {
            return;
        };
        self.extra_links.entry(file_ref).or_default().push(idx);
        self.live_count += 1;
        self.live_arena_bytes += added_bytes;
    }

    /// Remove apenas o hardlink específico `(file_ref, parent_ref, name)`, preservando outros links.
    pub fn remove_hardlink(&mut self, file_ref: u64, parent_ref: u64, name: &str) {
        if let Some(mut extras) = self.extra_links.remove(&file_ref) {
            let mut matched = None;
            for (pos, &idx) in extras.iter().enumerate() {
                let e = self.entries[idx as usize];
                if !e.is_deleted() && e.parent_ref == parent_ref && self.name_str(&e) == name {
                    matched = Some((pos, idx));
                    break;
                }
            }
            if let Some((pos, idx)) = matched {
                extras.swap_remove(pos);
                if !extras.is_empty() {
                    self.extra_links.insert(file_ref, extras);
                }
                self.mark_entry_deleted(idx);
                self.compact_if_needed();
                return;
            }
            if !extras.is_empty() {
                self.extra_links.insert(file_ref, extras);
            }
        }

        if let Some(&primary_idx) = self.ref_to_idx.get(&file_ref) {
            let primary = self.entries[primary_idx as usize];
            if !primary.is_deleted()
                && primary.parent_ref == parent_ref
                && self.name_str(&primary) == name
            {
                self.mark_entry_deleted(primary_idx);
                let promoted = self.extra_links.get_mut(&file_ref).and_then(|v| v.pop());
                if let Some(next_idx) = promoted {
                    if self.extra_links.get(&file_ref).is_some_and(Vec::is_empty) {
                        self.extra_links.remove(&file_ref);
                    }
                    self.ref_to_idx.insert(file_ref, next_idx);
                } else {
                    self.ref_to_idx.remove(&file_ref);
                }
                self.compact_if_needed();
            }
        }
    }

    /// Marca uma entrada (e todos os seus hardlinks) como removida, reciclando o slot.
    pub fn remove(&mut self, file_ref: u64) {
        let mut removed_any = false;
        if let Some(idx) = self.ref_to_idx.remove(&file_ref) {
            self.mark_entry_deleted(idx);
            removed_any = true;
        }
        if let Some(extras) = self.extra_links.remove(&file_ref) {
            for idx in extras {
                self.mark_entry_deleted(idx);
                removed_any = true;
            }
        }
        if removed_any {
            self.compact_if_needed();
        }
    }

    /// Reconstrói o caminho completo de um candidato `(parent_ref, name)` sem precisar estar inserido.
    pub fn reconstruct_path_for_parent(&self, parent_ref: u64, name: &str) -> Option<String> {
        let mut parts: Vec<&str> = Vec::with_capacity(8);
        parts.push(name);
        self.finish_reconstruct_path(parts, parent_ref)
    }

    fn push_name(&mut self, name: &str) -> Option<(u32, u16, u32, u16, [u8; 3])> {
        let name_bytes = name.as_bytes();
        let name_offset = u32::try_from(self.name_arena.len()).ok()?;
        let name_len = u16::try_from(name_bytes.len()).ok()?;
        self.name_arena.extend_from_slice(name_bytes);

        // ~80% dos nomes são ASCII já em minúsculas; reutiliza o mesmo slice na arena!
        if is_already_folded_ascii(name_bytes) {
            let mask = encode_mask_bytes(compute_char_mask(name_bytes));
            return Some((name_offset, name_len, name_offset, name_len, mask));
        }

        let folded = fold_str(name);
        let folded_bytes = folded.as_bytes();
        let folded_offset = u32::try_from(self.name_arena.len()).ok()?;
        let folded_len = u16::try_from(folded_bytes.len()).ok()?;
        let mask = encode_mask_bytes(compute_char_mask(folded_bytes));
        self.name_arena.extend_from_slice(folded_bytes);
        Some((name_offset, name_len, folded_offset, folded_len, mask))
    }

    #[inline]
    fn name_str(&self, e: &Entry) -> &str {
        let start = e.name_offset as usize;
        let end = start + e.name_len as usize;
        std::str::from_utf8(&self.name_arena[start..end]).unwrap_or("")
    }

    #[inline]
    fn folded_bytes(&self, e: &Entry) -> &[u8] {
        let start = e.folded_offset as usize;
        let end = start + e.folded_len as usize;
        &self.name_arena[start..end]
    }

    /// Verifica sem alocar `String` se todos os termos extras aparecem no nome ou nos ancestrais.
    fn matches_extra_terms_in_ancestors(
        &self,
        entry: &Entry,
        extra_terms: &[(&[u8], u32)],
    ) -> bool {
        if extra_terms.is_empty() {
            return true;
        }
        let mut remaining_mask = (1u32 << extra_terms.len().min(31)) - 1;

        // Testa o próprio nome primeiro.
        let self_mask = entry.mask_u32();
        let self_folded = self.folded_bytes(entry);
        for (i, &(term, tmask)) in extra_terms.iter().take(31).enumerate() {
            if (remaining_mask & (1 << i)) != 0
                && (self_mask & tmask) == tmask
                && fast_subsequence_match(term, self_folded)
            {
                remaining_mask &= !(1 << i);
            }
        }
        if remaining_mask == 0 {
            return true;
        }

        // Sobe na cadeia de diretórios pais (tipicamente 2 a 6 níveis, zero alocações).
        let mut curr = entry.parent_ref;
        let mut depth = 0usize;
        while depth < MAX_PATH_DEPTH && remaining_mask != 0 {
            if self.is_ntfs {
                if (curr & MFT_RECORD_MASK) == NTFS_ROOT_MFT_INDEX {
                    if !self.root_prefix_folded.is_empty() {
                        let rbytes = self.root_prefix_folded.as_bytes();
                        for (i, &(term, tmask)) in extra_terms.iter().take(31).enumerate() {
                            if (remaining_mask & (1 << i)) != 0
                                && (self.root_prefix_mask & tmask) == tmask
                                && fast_subsequence_match(term, rbytes)
                            {
                                remaining_mask &= !(1 << i);
                            }
                        }
                    }
                    break;
                }
            } else if curr == 0 {
                break;
            }
            let Some(&pidx) = self.ref_to_idx.get(&curr) else {
                return false;
            };
            let parent = &self.entries[pidx as usize];
            if parent.is_deleted() {
                return false;
            }
            let pmask = parent.mask_u32();
            let pfolded = self.folded_bytes(parent);
            for (i, &(term, tmask)) in extra_terms.iter().take(31).enumerate() {
                if (remaining_mask & (1 << i)) != 0
                    && (pmask & tmask) == tmask
                    && fast_subsequence_match(term, pfolded)
                {
                    remaining_mask &= !(1 << i);
                }
            }
            curr = parent.parent_ref;
            depth += 1;
        }
        remaining_mask == 0
    }

    #[inline]
    fn is_ntfs_metafile_entry(&self, entry: &Entry) -> bool {
        if !self.is_ntfs {
            return false;
        }
        let rec = entry.file_ref & MFT_RECORD_MASK;
        rec < NTFS_RESERVED_MFT_LIMIT
            && rec != NTFS_ROOT_MFT_INDEX
            && self.folded_bytes(entry).starts_with(b"$")
    }

    /// Classifica a cadeia de ancestrais de `entry` sem alocar heap:
    /// rejeita órfãos, metafiles internos NTFS (`< 24` iniciados por `$`, incluindo `$Extend\*`)
    /// e `excluded_dirs` antes da competição pela `shortlist`, além de identificar
    /// `deprioritized_dirs` e profundidade.
    fn classify_ancestors(
        &self,
        entry: &Entry,
        excluded_lower: &[String],
        deprioritized_lower: &[String],
    ) -> AncestorClass {
        if self.is_ntfs_metafile_entry(entry) {
            return AncestorClass::ExcludedOrOrphan;
        }

        let mut segs_rev: [&[u8]; MAX_PATH_DEPTH + 1] = [&[]; MAX_PATH_DEPTH + 1];
        let mut count = 0usize;

        fn push_segment<'a>(
            segs: &mut [&'a [u8]; MAX_PATH_DEPTH + 1],
            count: &mut usize,
            seg: &'a [u8],
        ) {
            if seg.contains(&b'\\') {
                // Raízes do modo fallback (ex.: `c:\users\eli\desktop`) podem conter múltiplos segmentos.
                for part in seg.rsplit(|&b| b == b'\\') {
                    if !part.is_empty() && *count < segs.len() {
                        segs[*count] = part;
                        *count += 1;
                    }
                }
            } else if !seg.is_empty() && *count < segs.len() {
                segs[*count] = seg;
                *count += 1;
            }
        }

        push_segment(&mut segs_rev, &mut count, self.folded_bytes(entry));

        let mut curr = entry.parent_ref;
        let mut depth = 0usize;
        let mut reached_root = false;

        while depth < MAX_PATH_DEPTH {
            if self.is_ntfs {
                if (curr & MFT_RECORD_MASK) == NTFS_ROOT_MFT_INDEX {
                    if !self.root_prefix_folded.is_empty() && count < segs_rev.len() {
                        segs_rev[count] = self.root_prefix_folded.as_bytes();
                        count += 1;
                    }
                    reached_root = true;
                    break;
                }
            } else if curr == 0 {
                reached_root = true;
                break;
            }

            let Some(&pidx) = self.ref_to_idx.get(&curr) else {
                return AncestorClass::ExcludedOrOrphan;
            };
            let parent = &self.entries[pidx as usize];
            if parent.is_deleted() || self.is_ntfs_metafile_entry(parent) {
                return AncestorClass::ExcludedOrOrphan;
            }
            push_segment(&mut segs_rev, &mut count, self.folded_bytes(parent));
            curr = parent.parent_ref;
            depth += 1;
        }

        if !reached_root {
            return AncestorClass::ExcludedOrOrphan;
        }

        let active = &segs_rev[..count];
        if excluded_lower
            .iter()
            .any(|pat| segments_rev_match_pattern(active, pat.as_bytes()))
        {
            return AncestorClass::ExcludedOrOrphan;
        }
        if deprioritized_lower
            .iter()
            .any(|pat| segments_rev_match_pattern(active, pat.as_bytes()))
        {
            return AncestorClass::Deprioritized { depth: count };
        }
        AncestorClass::Normal { depth: count }
    }

    /// Reconstrói o caminho completo (`C:\pasta\arquivo.ext`) de forma lazy a partir do `entry_idx`.
    /// Retorna `None` se a cadeia de pais estiver quebrada/órfã (ex.: entrada antiga da MFT).
    pub fn reconstruct_path(&self, entry_idx: usize) -> Option<String> {
        let entry = self.entries.get(entry_idx)?;
        if entry.is_deleted() {
            return None;
        }

        let mut parts: Vec<&str> = Vec::with_capacity(8);
        parts.push(self.name_str(entry));
        self.finish_reconstruct_path(parts, entry.parent_ref)
    }

    fn finish_reconstruct_path<'a>(
        &'a self,
        mut parts: Vec<&'a str>,
        mut curr_parent: u64,
    ) -> Option<String> {
        let mut depth = 0usize;

        while depth < MAX_PATH_DEPTH {
            if self.is_ntfs {
                if (curr_parent & MFT_RECORD_MASK) == NTFS_ROOT_MFT_INDEX {
                    let mut full = String::with_capacity(self.root_prefix.len() + parts.len() * 16);
                    full.push_str(&self.root_prefix);
                    for part in parts.iter().rev() {
                        full.push('\\');
                        full.push_str(part);
                    }
                    return Some(full);
                }
            } else if curr_parent == 0 {
                let mut full = String::with_capacity(parts.len() * 16);
                for (i, part) in parts.iter().rev().enumerate() {
                    if i > 0 && !full.ends_with('\\') {
                        full.push('\\');
                    }
                    full.push_str(part);
                }
                return Some(full);
            }

            let &parent_idx = self.ref_to_idx.get(&curr_parent)?;
            let parent = self.entries.get(parent_idx as usize)?;
            if parent.is_deleted() {
                return None;
            }
            parts.push(self.name_str(parent));
            curr_parent = parent.parent_ref;
            depth += 1;
        }

        None
    }

    /// Busca rápida com pré-filtro bitmask O(1) + filtragem de ancestrais + fuzzy scoring completo.
    pub fn search(
        &self,
        q: &ParsedQuery,
        cancel: &CancelToken,
        excluded_lower: &[String],
        deprioritized_lower: &[String],
        max_candidates: usize,
        out: &mut Vec<SearchItem>,
    ) {
        let folders_only = q.mode == QueryMode::Folders;
        if q.terms.is_empty() {
            return;
        }
        if !folders_only && q.folded.chars().count() < 2 {
            return;
        }

        // Em consultas com caminho (`winfind\plano`), separa por `\` também.
        let split_terms: Vec<&str> = q
            .terms
            .iter()
            .flat_map(|t| t.split(['\\', '/']))
            .filter(|s| !s.is_empty())
            .collect();
        if split_terms.is_empty() {
            return;
        }

        let anchor_term = split_terms[split_terms.len() - 1].as_bytes();
        let anchor_mask = compute_char_mask(anchor_term);
        let extra_terms: Vec<(&[u8], u32)> = split_terms[..split_terms.len() - 1]
            .iter()
            .map(|&s| {
                let b = s.as_bytes();
                (b, compute_char_mask(b))
            })
            .collect();
        let multi_term = !extra_terms.is_empty();

        // 1) Varredura linear super rápida na tabela de 32 bytes (bitmask rejeita >90% sem tocar na arena).
        let shortlist_cap = (max_candidates * 4).clamp(64, 256);
        let mut shortlist: Vec<(i32, bool, usize)> = Vec::with_capacity(shortlist_cap);
        let mut min_in_shortlist = i32::MAX;
        let mut min_pos_in_shortlist = 0usize;

        for (idx, entry) in self.entries.iter().enumerate() {
            if (idx & 8191) == 0 && cancel.is_cancelled() {
                return;
            }
            if entry.is_deleted() {
                continue;
            }
            if folders_only && !entry.is_dir() {
                continue;
            }
            if (entry.mask_u32() & anchor_mask) != anchor_mask {
                continue;
            }
            if usize::from(entry.folded_len) < anchor_term.len() {
                continue;
            }

            let folded = self.folded_bytes(entry);
            if !fast_subsequence_match(anchor_term, folded) {
                continue;
            }

            let base_quick = quick_name_rank(anchor_term, folded, entry.is_dir());
            if shortlist.len() >= shortlist_cap && base_quick <= min_in_shortlist {
                continue;
            }

            if multi_term && !self.matches_extra_terms_in_ancestors(entry, &extra_terms) {
                continue;
            }

            // Filtra metafiles, órfãos e `excluded_dirs` ANTES de competir por vaga na shortlist,
            // e penaliza `deprioritized_dirs` + profundidade já na Fase 1.
            let (quick, deprioritized) =
                match self.classify_ancestors(entry, excluded_lower, deprioritized_lower) {
                    AncestorClass::ExcludedOrOrphan => continue,
                    AncestorClass::Deprioritized { depth } => {
                        let depth_pen = (depth as i32 * 4).min(48);
                        (base_quick - 350 - depth_pen, true)
                    }
                    AncestorClass::Normal { depth } => {
                        let depth_pen = (depth as i32 * 4).min(48);
                        (base_quick - depth_pen, false)
                    }
                };

            if shortlist.len() >= shortlist_cap && quick <= min_in_shortlist {
                continue;
            }

            if shortlist.len() < shortlist_cap {
                if quick < min_in_shortlist {
                    min_in_shortlist = quick;
                    min_pos_in_shortlist = shortlist.len();
                }
                shortlist.push((quick, deprioritized, idx));
            } else {
                shortlist[min_pos_in_shortlist] = (quick, deprioritized, idx);
                // Recalcula o mínimo apenas quando de fato promovemos um candidato superior.
                min_in_shortlist = i32::MAX;
                for (i, &(s, _, _)) in shortlist.iter().enumerate() {
                    if s < min_in_shortlist {
                        min_in_shortlist = s;
                        min_pos_in_shortlist = i;
                    }
                }
            }
        }

        if cancel.is_cancelled() || shortlist.is_empty() {
            return;
        }

        // 2) Pontua toda a shortlist com fuzzy matching completo antes de ordenar e truncar.
        let anchor_str = split_terms[split_terms.len() - 1];
        let term_strings: Vec<String> = if multi_term {
            split_terms.iter().map(|&s| s.to_string()).collect()
        } else {
            Vec::new()
        };
        let mut candidates: Vec<SearchItem> = Vec::with_capacity(shortlist.len());

        for &(_, deprioritized, idx) in &shortlist {
            if cancel.is_cancelled() {
                break;
            }
            let entry = &self.entries[idx];
            let raw_name = self.name_str(entry);

            let Some(full_path) = self.reconstruct_path(idx) else {
                continue;
            };
            let full_folded = fold_str(&full_path);

            if is_path_excluded(&full_folded, excluded_lower) {
                continue;
            }

            let path_buf = PathBuf::from(&full_path);
            let title = if !self.is_ntfs && entry.parent_ref == 0 {
                path_buf
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| raw_name.to_string())
            } else {
                raw_name.to_string()
            };

            let (score, match_positions) = if multi_term {
                let Some(path_match) = fuzzy_match_terms(&term_strings, &full_path) else {
                    continue;
                };
                let title_pos = fuzzy_match(anchor_str, &title)
                    .map(|m| m.positions)
                    .unwrap_or_default();
                (path_match.score, title_pos)
            } else {
                let Some(m) = fuzzy_match(anchor_str, &title) else {
                    continue;
                };
                (m.score, m.positions)
            };

            let kind = if entry.is_dir() {
                ItemKind::Folder
            } else {
                ItemKind::File
            };
            let mut final_score = score + kind.type_boost();
            if deprioritized || is_path_deprioritized(&full_folded, deprioritized_lower) {
                final_score -= 350;
            }
            let depth = full_path.bytes().filter(|&b| b == b'\\').count() as i64;
            final_score -= (depth * 4).min(48);

            let subtitle = path_buf
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| full_path.clone());
            let icon_key = IconKey::for_path(&path_buf, entry.is_dir());

            candidates.push(SearchItem {
                id: format!("fs:{full_folded}"),
                title,
                subtitle,
                kind,
                score: final_score,
                match_positions,
                action: Action::OpenPath {
                    path: path_buf,
                    args: None,
                    working_dir: None,
                },
                icon_key,
            });
        }

        candidates.sort_unstable_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| a.id.len().cmp(&b.id.len()))
                .then_with(|| a.title.cmp(&b.title))
        });
        candidates.truncate(max_candidates);
        out.extend(candidates);
    }
}

#[inline]
fn is_already_folded_ascii(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|&b| b.is_ascii() && !b.is_ascii_uppercase())
}

#[inline]
fn quick_name_rank(query: &[u8], name: &[u8], is_dir: bool) -> i32 {
    let mut score = if is_dir { 25 } else { 0 };
    if name == query {
        score += 500;
    } else if name.starts_with(query) {
        score += 320;
    } else {
        score += 80;
    }
    let extra = name.len().saturating_sub(query.len()).min(120) as i32;
    score - extra
}

/// Normaliza padrão de pasta de `excluded_dirs` / `deprioritized_dirs`:
/// converte `/` em `\`, remove barras nas bordas e aplica `fold_str`.
pub(crate) fn normalize_dir_pattern(raw: &str) -> String {
    let replaced = raw.trim().replace('/', "\\");
    let trimmed = replaced.trim_matches('\\');
    fold_str(trimmed)
}

pub(crate) fn is_path_excluded(full_folded: &str, excluded_lower: &[String]) -> bool {
    excluded_lower
        .iter()
        .any(|pat| path_matches_segment(full_folded, pat))
}

fn is_path_deprioritized(full_folded: &str, deprioritized_lower: &[String]) -> bool {
    deprioritized_lower
        .iter()
        .any(|pat| path_matches_segment(full_folded, pat))
}

/// Verifica sem alocar se `pat_bytes` (`\`-separado, já normalizado) casa com segmentos contíguos
/// em `segs_rev` (armazenados da folha para a raiz).
fn segments_rev_match_pattern(segs_rev: &[&[u8]], pat_bytes: &[u8]) -> bool {
    if pat_bytes.is_empty() || segs_rev.is_empty() {
        return false;
    }
    if !pat_bytes.contains(&b'\\') {
        return segs_rev.contains(&pat_bytes);
    }
    let mut pat_parts: [&[u8]; 16] = [&[]; 16];
    let mut pcount = 0usize;
    for part in pat_bytes.split(|&b| b == b'\\') {
        if !part.is_empty() {
            if pcount >= pat_parts.len() {
                return false;
            }
            pat_parts[pcount] = part;
            pcount += 1;
        }
    }
    if pcount == 0 || pcount > segs_rev.len() {
        return false;
    }
    // Em `segs_rev`, o índice `start` corresponde ao último segmento do padrão (`pat_parts[pcount - 1]`),
    // e `start + k` corresponde a `pat_parts[pcount - 1 - k]`.
    for start in 0..=(segs_rev.len() - pcount) {
        let mut all_eq = true;
        for k in 0..pcount {
            if segs_rev[start + k] != pat_parts[pcount - 1 - k] {
                all_eq = false;
                break;
            }
        }
        if all_eq {
            return true;
        }
    }
    false
}

/// Verifica se `pat` (já em minúsculas) aparece como segmento ou subcaminho completo em `full_folded`.
pub(crate) fn path_matches_segment(full_folded: &str, pat: &str) -> bool {
    let pat = pat.trim_matches('\\');
    if pat.is_empty() {
        return false;
    }
    let mut start = 0usize;
    while let Some(pos) = full_folded[start..].find(pat) {
        let abs = start + pos;
        let left_ok = abs == 0 || full_folded.as_bytes()[abs - 1] == b'\\';
        let end = abs + pat.len();
        let right_ok = end == full_folded.len() || full_folded.as_bytes()[end] == b'\\';
        if left_ok && right_ok {
            return true;
        }
        // Avança respeitando fronteira de caractere UTF-8 (evita panic em caracteres multi-byte).
        let step = full_folded[abs..].chars().next().map_or(1, char::len_utf8);
        start = abs + step;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lazy_path_reconstruction_and_delete_work() {
        let mut vol = VolumeIndex::with_capacity("D:".into(), "D:".into(), true, 16);
        let root = NTFS_ROOT_MFT_INDEX | (5u64 << 48);
        vol.upsert(100, root, "winfind", true);
        vol.upsert(101, 100, "PLANO.md", false);
        vol.upsert(102, 100, "src", true);
        vol.upsert(103, 102, "main.rs", false);

        assert_eq!(
            vol.reconstruct_path(1).as_deref(),
            Some(r"D:\winfind\PLANO.md")
        );
        assert_eq!(
            vol.reconstruct_path(3).as_deref(),
            Some(r"D:\winfind\src\main.rs")
        );

        let q = ParsedQuery::parse("winfind plano");
        let mut out = Vec::new();
        vol.search(&q, &CancelToken::never(), &[], &[], 20, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].title, "PLANO.md");

        vol.remove(101);
        assert_eq!(vol.live_len(), 3);
        out.clear();
        vol.search(&q, &CancelToken::never(), &[], &[], 20, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn excluded_and_deprioritized_dirs_work() {
        let mut vol = VolumeIndex::with_capacity("C:".into(), "C:".into(), true, 16);
        let root = NTFS_ROOT_MFT_INDEX;
        vol.upsert(10, root, "$Recycle.Bin", true);
        vol.upsert(11, 10, "segredo.txt", false);
        vol.upsert(20, root, "node_modules", true);
        vol.upsert(21, 20, "app.js", false);
        vol.upsert(30, root, "projetos", true);
        vol.upsert(31, 30, "app.js", false);

        let q = ParsedQuery::parse("segredo");
        let excl = vec!["$recycle.bin".into()];
        let deprio = vec!["node_modules".into()];
        let mut out = Vec::new();
        vol.search(&q, &CancelToken::never(), &excl, &deprio, 20, &mut out);
        assert!(out.is_empty());

        let q2 = ParsedQuery::parse("app.js");
        vol.search(&q2, &CancelToken::never(), &excl, &deprio, 20, &mut out);
        assert_eq!(out.len(), 2);
        out.sort_by_key(|a| std::cmp::Reverse(a.score));
        assert!(out[0].subtitle.contains("projetos"));
    }

    #[test]
    fn folders_prefix_filters_only_directories() {
        let mut vol = VolumeIndex::with_capacity("D:".into(), "D:".into(), true, 8);
        vol.upsert(10, NTFS_ROOT_MFT_INDEX, "projetos", true);
        vol.upsert(11, 10, "projetos.txt", false);

        let q = ParsedQuery::parse("/proj");
        let mut out = Vec::new();
        vol.search(&q, &CancelToken::never(), &[], &[], 20, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind, ItemKind::Folder);
    }

    #[test]
    fn path_matches_segment_multibyte_utf8_never_panics() {
        // Padrões começando por caractere multi-byte que aparecem no meio de um segmento.
        assert!(!path_matches_segment(r"c:\pasta\fooßbar\arq.txt", "ß"));
        assert!(path_matches_segment(r"c:\pasta\ß\arq.txt", "ß"));
        assert!(!path_matches_segment(r"c:\docs\a–b\file.txt", "–"));
        assert!(!path_matches_segment(r"c:\docs\🎉party\a.txt", "🎉"));
        assert!(path_matches_segment(r"c:\docs\🎉\a.txt", "🎉"));
    }

    #[test]
    fn shortlist_not_exhausted_by_excluded_or_deprioritized_dirs() {
        let mut vol = VolumeIndex::with_capacity("C:".into(), "C:".into(), true, 256);
        let root = NTFS_ROOT_MFT_INDEX;
        vol.upsert(100, root, "Windows", true);
        vol.upsert(101, 100, "WinSxS", true);
        vol.upsert(102, root, "node_modules", true);
        vol.upsert(103, root, "Projetos", true);

        // 150 cópias em WinSxS (excluído) e 150 em node_modules (deprioritizado) ANTES do arquivo real.
        let mut next_ref = 200u64;
        for i in 0..150 {
            let sub = next_ref;
            next_ref += 1;
            vol.upsert(sub, 101, &format!("pkg_{i}"), true);
            vol.upsert(next_ref, sub, "package.json", false);
            next_ref += 1;
        }
        for i in 0..150 {
            let sub = next_ref;
            next_ref += 1;
            vol.upsert(sub, 102, &format!("dep_{i}"), true);
            vol.upsert(next_ref, sub, "package.json", false);
            next_ref += 1;
        }
        vol.upsert(next_ref, 103, "package.json", false);

        let excl = vec![normalize_dir_pattern(r"Windows/WinSxS")];
        let deprio = vec![normalize_dir_pattern("node_modules")];
        let q = ParsedQuery::parse("package.json");
        let mut out = Vec::new();
        vol.search(&q, &CancelToken::never(), &excl, &deprio, 20, &mut out);

        assert!(!out.is_empty());
        assert_eq!(out[0].subtitle, r"C:\Projetos");
        assert!(
            !out.iter().any(|it| it.subtitle.contains("WinSxS")),
            "nenhum item de WinSxS pode vazar"
        );
    }

    #[test]
    fn multi_term_with_drive_letter_matches_volume() {
        let mut vol = VolumeIndex::with_capacity("D:".into(), "D:".into(), true, 16);
        let root = NTFS_ROOT_MFT_INDEX;
        vol.upsert(100, root, "winfind", true);
        vol.upsert(101, 100, "PLANO.md", false);

        let q = ParsedQuery::parse(r"D:\winfind\plano");
        let mut out = Vec::new();
        vol.search(&q, &CancelToken::never(), &[], &[], 20, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].title, "PLANO.md");

        let wrong_drive = ParsedQuery::parse("C: plano");
        out.clear();
        vol.search(&wrong_drive, &CancelToken::never(), &[], &[], 20, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn ntfs_metafile_filter_blocks_extend_and_keeps_user_dollar_dirs() {
        let mut vol = VolumeIndex::with_capacity("D:".into(), "D:".into(), true, 16);
        let root = NTFS_ROOT_MFT_INDEX;
        // Record 11 = $Extend; record 0 = $MFT
        vol.upsert(0, root, "$MFT", false);
        vol.upsert(11, root, "$Extend", true);
        vol.upsert(200, 11, "$UsnJrnl", false);
        // Pasta legítima do usuário na raiz (FRN >= 24)
        vol.upsert(300, root, "$Backup", true);
        vol.upsert(301, 300, "dados.txt", false);

        let mut out = Vec::new();
        vol.search(
            &ParsedQuery::parse("usnjrnl"),
            &CancelToken::never(),
            &[],
            &[],
            20,
            &mut out,
        );
        assert!(out.is_empty(), "$Extend\\$UsnJrnl deve ser filtrado");

        vol.search(
            &ParsedQuery::parse("$backup"),
            &CancelToken::never(),
            &[],
            &[],
            20,
            &mut out,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].title, "$Backup");
    }

    #[test]
    fn upsert_dedups_arena_recycles_slots_and_tracks_hardlinks() {
        let mut vol = VolumeIndex::with_capacity("C:".into(), "C:".into(), true, 8);
        let root = NTFS_ROOT_MFT_INDEX;
        vol.upsert(100, root, "a", true);
        vol.upsert(101, root, "b", true);
        vol.upsert(200, 100, "arquivo.txt", false);
        let arena_before = vol.arena_len();
        // Upsert repetido com mesmo nome/pai não cresce a arena.
        vol.upsert(200, 100, "arquivo.txt", false);
        assert_eq!(vol.arena_len(), arena_before);

        // Hardlink adicional para o mesmo FRN.
        vol.upsert_hardlink(200, 101, "copia.txt", false);
        assert_eq!(vol.live_len(), 4);

        // Remove apenas o link principal -> segundo link sobrevive.
        vol.remove_hardlink(200, 100, "arquivo.txt");
        assert_eq!(vol.live_len(), 3);
        let mut out = Vec::new();
        vol.search(
            &ParsedQuery::parse("copia.txt"),
            &CancelToken::never(),
            &[],
            &[],
            10,
            &mut out,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].subtitle, r"C:\b");

        // Remoção e reinserção reciclam slots em `entries`.
        let raw_before = vol.raw_len();
        vol.remove(200);
        vol.upsert(201, 100, "novo.txt", false);
        assert_eq!(vol.raw_len(), raw_before);

        vol.compact_arena();
        assert!(vol.arena_len() <= arena_before + 32);
    }
}
