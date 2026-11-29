#ifndef FLIGHT_H
#define FLIGHT_H
#include <stdbool.h>
#include <stdint.h>
typedef enum { FLIGHT_IDLE, FLIGHT_SUBMITTED, FLIGHT_OBSERVED } Flight;
static inline bool blocks_destruction(Flight state,uint64_t id,uint64_t resource) {
    return state!=FLIGHT_IDLE && (id==0 || id==resource);
}
static inline bool can_cancel_unsubmitted(Flight flight, bool invoked, bool busy, bool has_fence) {
    return flight==FLIGHT_IDLE && !invoked && !busy && !has_fence;
}
#endif
